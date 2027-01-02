//! Moves the old installation into this one (docs/rename.md, 4.1 to 4.3.1, 4.7,
//! 4.9 and 4.10): a state machine whose state is in `move.json`. It draws
//! nothing. What a screen needs comes out as one [`Screen`].
//!
//! Every call blocks and can take long: the window runs it on a thread of its
//! own.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::claude_session;
use crate::daemon::{DaemonResponse, DaemonStatus};
use crate::names::{Names, NEW, OLD};
use crate::old_install::{self, Daemon, Found, Kind, Old, OldFile, Processes, Role, TabRef};
use crate::old_rush::{OldRush, Stopped};
use crate::resume_guard::{Answer, Guard, Places, WATCH};
use crate::store::{Saved, SavedDesk, SavedTab, SavedWorkspace};
use crate::SessionId;

const FILE: &str = "workspaces.json";
/// The wait for the processes of the stop, and the wait after `SIGKILL`.
const STOP_WAIT: Duration = Duration::from_secs(30);
const KILL_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);
/// How long an "unknown" is asked again, and how often in that time.
const AGAIN: Duration = Duration::from_millis(200);
const AGAIN_TIMES: usize = 5;

#[cfg(all(feature = "trial-stops", not(debug_assertions)))]
compile_error!("the feature `trial-stops` is for the trial and is not for a release build");

/// The process table, with the working folder of a process.
pub trait Machine: Processes + Send + Sync {
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
}

pub trait Signals: Send + Sync {
    /// `SIGKILL` to one process.
    fn kill(&self, pid: u32) -> io::Result<()>;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
    fn sleep(&self, duration: Duration);
}

pub trait Disk: Send + Sync {
    /// The free bytes of the volume of `path`. `None` when it cannot be read.
    fn free(&self, path: &Path) -> Option<u64>;
    fn same_volume(&self, a: &Path, b: &Path) -> bool;
}

/// Writes the steps once: `move.json` and `RUSTERM_TRIAL_STOP` take their
/// names from here.
macro_rules! steps {
    ($($(#[$mark:meta])? $step:ident = $name:literal,)+) => {
        /// The steps of `move.json`. Each but `idle` and `done` has its stop
        /// points.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub enum Step {
            $($(#[$mark])? #[serde(rename = $name)] $step,)+
        }

        impl Step {
            pub const ALL: &'static [Step] = &[$(Step::$step,)+];

            /// As `move.json` and `RUSTERM_TRIAL_STOP` write it.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$step => $name,)+
                }
            }
        }
    };
}

steps! {
    #[default]
    Idle = "idle",
    CopyFile = "copy_file",
    Check = "check",
    Confirm = "confirm",
    CopyProfiles = "copy_profiles",
    SetAside = "set_aside",
    LastCheck = "last_check",
    StopSend = "stop_send",
    StopWait = "stop_wait",
    StopRush = "stop_rush",
    Commit = "commit",
    Restore = "restore",
    Done = "done",
    MoveBack = "move_back",
    MoveIn = "move_in",
}

/// The two points of a step where the move can be ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// The state is written, the action has not begun.
    Before,
    /// The action is done, the next state is not written.
    After,
    /// Inside `set_aside` and `move_back`, between their two writes. The trial
    /// has no name for it.
    Noted,
}

/// Called at each point. `false` ends the call there, as a crash would: nothing
/// more is written and nothing is cleaned up.
pub type Stops = Arc<dyn Fn(Step, Edge) -> bool + Send + Sync>;

pub type Faults = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

/// Everything outside.
#[derive(Clone)]
pub struct Env {
    pub old: Old,
    pub home: PathBuf,
    /// Rusterm's data folder: `workspaces.json`, `move.json`, `move.lock`.
    pub data: PathBuf,
    /// The program of this installation, as the process table shows it.
    pub program: String,
    pub daemon_socket: PathBuf,
    pub control_socket: PathBuf,
    /// Where the sockets and the old runtime folders in `/tmp` are.
    pub tmp: PathBuf,
    pub machine: Arc<dyn Machine>,
    pub signals: Arc<dyn Signals>,
    pub clock: Arc<dyn Clock>,
    pub disk: Arc<dyn Disk>,
    /// All of step 10: the old rush daemon is stopped and its records are
    /// taken over, before anything starts a new one. It can take long.
    pub stop_rush: Arc<dyn Fn() -> OldRush + Send + Sync>,
    pub stops: Stops,
    /// Asked before each write, sync and rename of the move: an error stands
    /// for one of the disk.
    pub fault: Faults,
    /// How long one request to a background program waits.
    pub answer_wait: Duration,
    /// How long a late answer is asked again.
    pub answer_limit: Duration,
}

/// Another Rusterm holds `move.lock`.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    Busy { pid: Option<u32> },
    Failed(String),
}

/// What the old window means for the first screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    Closed,
    Open,
    /// It runs its tabs itself: they end when it closes.
    OpenRunsTabs,
}

/// The dialog of step 6.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Confirmation {
    pub tabs: usize,
    /// Step 9a or "Try again" found a difference.
    pub changed: bool,
    /// Claude tabs without a saved id.
    pub no_id: Vec<String>,
    /// Tabs that may not be resumed automatically.
    pub unsure: Vec<String>,
    /// Why nothing could be checked.
    pub unchecked: Option<String>,
    /// The tabs of the copy with a saved conversation, and those without one.
    pub resumable: usize,
    pub others: usize,
    /// Tabs whose conversation runs in the background.
    pub background: Vec<String>,
}

/// What is still due after the commit (5.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum After {
    /// The import of rush's records, then rustermd.
    Service,
    /// A new start that opens the tabs.
    Tabs,
    /// "Your tabs are now in Rusterm".
    Report,
}

/// What a screen says beside its own values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Around {
    /// The tabs that run in the old app. `None` when it does not answer.
    pub running: Option<usize>,
    /// The saved tabs with a conversation, and those without one.
    pub resumable: usize,
    pub others: usize,
    /// The old background program was asked for so many seconds in vain.
    pub unanswered: Option<u64>,
}

/// One value for each approved screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screen {
    /// Nothing to move, or the move is over: a normal start.
    Normal,
    Found {
        tabs: usize,
        window: Window,
    },
    FoundNoTabs {
        window_open: bool,
    },
    CannotReach,
    FileUnreadable,
    FileMissing,
    Confirm(Confirmation),
    /// "Your tabs were not moved": all tabs run.
    FailedBefore {
        reason: String,
    },
    /// "The move did not finish": the tabs were stopped, or may have been.
    FailedAfter {
        reason: String,
    },
    StillStopping,
    HangarOpened {
        tabs: usize,
    },
    OwnFileAppeared,
    /// Step 11 is done. Steps 12 and 13 are the window's.
    Moved(Report),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// A custom profile was copied.
    pub sign_in_again: bool,
    /// Why the old rush daemon was left running: its records are lost.
    pub rush_left: Option<String>,
    /// The folder of the old rush daemon that the new one imports from.
    pub rush_source: Option<PathBuf>,
    /// A file that could not be merged. It is kept under this name.
    pub unmerged: Option<PathBuf>,
}

impl Report {
    /// What the stop of the old rush daemon returned. The caller that starts the
    /// new daemon gives it to `old_rush::start_importing`, so that the import
    /// cannot be left out or come after another start.
    #[must_use]
    pub fn old_rush(&self) -> OldRush {
        saved_rush(self.rush_left.as_deref(), self.rush_source.clone())
    }
}

fn saved_rush(left: Option<&str>, source: Option<PathBuf>) -> OldRush {
    let stopped = left.map_or(Stopped::Stopped, |reason| {
        Stopped::LeftRunning(reason.to_owned())
    });
    OldRush::restore(stopped, source)
}

/// What is said about a file that could not be merged.
#[must_use]
pub fn unmerged_note(kept: &Path) -> String {
    format!(
        "{}'s tab file could not be merged. It is kept as {}.",
        OLD.app,
        kept.display()
    )
}

/// Where the work is, for the screens "checking" and "progress".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub step: Step,
}

/// What the guard says about one saved conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resume {
    /// The end of its chain can be resumed.
    Free {
        end: String,
    },
    Held,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub tab_id: Option<String>,
    pub name: String,
    pub profile: String,
    pub id: String,
    pub answer: Resume,
}

/// Why `move-back` or `move-in` changed nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    OldNames,
    /// rustermd or a Rusterm window runs.
    RustermRuns,
    /// An old window or background program runs; its tabs.
    HangarRuns {
        tabs: Vec<String>,
    },
    /// Hangar would open these a second time.
    Conversations {
        held: Vec<Conversation>,
    },
    OldFile(String),
    /// `move-in` was not confirmed: tabs made in Rusterm are in its file.
    NotConfirmed,
    Failed(String),
}

/// What `move-back` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Returned {
    /// Ids that are newer than those of the old file, to resume by hand.
    /// `answer` is `Free` with the session in which it is now, or `Unknown`.
    pub newer: Vec<Conversation>,
    /// A file that could not be merged. It is kept under this name.
    pub unmerged: Option<PathBuf>,
}

/// What a file at the old place adds to the new one.
enum Added {
    Nothing,
    Merged(Box<Saved>),
    /// Together they would not be a valid file.
    NotValid,
}

/// The holder of `move.lock`.
pub struct Mover {
    env: Env,
    /// The name that the question of `move-in` gave, until it is used.
    before_move: Option<PathBuf>,
    _lock: File,
}

impl Env {
    /// The move of the running program. `None` without an old installation,
    /// also for the Hive preview, which has files of its own.
    ///
    /// # Errors
    ///
    /// The home folder is not known.
    pub fn of_this_installation() -> Result<Option<Self>, &'static str> {
        use crate::names::{CLI_HIVE, CLI_PREVIEW, CURRENT};
        let channel = crate::instance_name();
        if channel == CLI_HIVE {
            return Ok(None);
        }
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or("HOME is not set.")?;
        Ok(Self::of_this_mac(
            &CURRENT,
            &OLD,
            channel == CLI_PREVIEW,
            Path::new(&home),
            Path::new("/tmp"),
            crate::peer::own_uid(),
        ))
    }

    /// `None` when `current` has the old names: there is no old installation,
    /// and `move-in` and `move-back` refuse.
    pub fn of_this_mac(
        current: &Names,
        old: &Names,
        preview: bool,
        home: &Path,
        sockets: &Path,
        uid: u32,
    ) -> Option<Self> {
        let found = Old::new(current, old, preview, home, sockets, uid)?;
        let program = if preview {
            format!("{}-preview", current.cli)
        } else {
            current.cli.to_owned()
        };
        let mac = Arc::new(Mac);
        let (rush_home, channel) = (home.to_owned(), found.program.clone());
        let rush_tmp = sockets.to_owned();
        Some(Self {
            old: found,
            home: home.to_owned(),
            data: home.join("Library/Application Support").join(&program),
            daemon_socket: sockets.join(format!("{program}-pty-{uid}.sock")),
            control_socket: sockets.join(format!("{program}-ctl-{uid}.sock")),
            program,
            tmp: sockets.to_owned(),
            machine: mac.clone(),
            signals: mac.clone(),
            clock: mac.clone(),
            disk: mac,
            stop_rush: Arc::new(move || {
                crate::old_rush::stop_old_rush(&rush_home, &rush_tmp, &channel)
            }),
            stops: trial_stops(),
            fault: Arc::new(|| Ok(())),
            answer_wait: Duration::from_secs(3),
            answer_limit: Duration::from_secs(30),
        })
    }
}

/// This Mac.
struct Mac;

impl Processes for Mac {
    fn list(&self) -> Option<Vec<old_install::Process>> {
        old_install::MacProcesses.list()
    }
    fn args(&self, pid: u32) -> Option<Vec<String>> {
        old_install::MacProcesses.args(pid)
    }
    fn program(&self, pid: u32) -> Option<PathBuf> {
        old_install::MacProcesses.program(pid)
    }
    fn start(&self, pid: u32) -> Option<u64> {
        old_install::MacProcesses.start(pid)
    }
}

impl Machine for Mac {
    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        crate::folder::of_process(pid)
    }
}

impl Signals for Mac {
    fn kill(&self, pid: u32) -> io::Result<()> {
        // Never 0 or a negative id, which name a group or everything.
        let pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&pid| pid > 1)
            .ok_or_else(|| io::Error::other("no process id"))?;
        // SAFETY: `kill` has no memory preconditions.
        match unsafe { libc::kill(pid, libc::SIGKILL) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Clock for Mac {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

impl Disk for Mac {
    fn free(&self, path: &Path) -> Option<u64> {
        let path = c_path(existing(path)).ok()?;
        // SAFETY: an all-zero `statvfs` is valid, and both pointers are live.
        unsafe {
            let mut found: libc::statvfs = std::mem::zeroed();
            (libc::statvfs(path.as_ptr(), &mut found) == 0)
                .then(|| u64::from(found.f_bavail).saturating_mul(found.f_frsize))
        }
    }
    fn same_volume(&self, a: &Path, b: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let device = |path| fs::metadata(existing(path)).map(|found| found.dev()).ok();
        device(a).is_some() && device(a) == device(b)
    }
}

/// `path` or the nearest folder above it that exists.
fn existing(path: &Path) -> &Path {
    path.ancestors().find(|p| p.exists()).unwrap_or(path)
}

#[cfg(not(feature = "trial-stops"))]
fn trial_stops() -> Stops {
    Arc::new(|_, _| true)
}

/// `RUSTERM_TRIAL_STOP=<step>:before|after[:hold]`: ends at once, as a crash
/// would, or waits there to be killed.
#[cfg(feature = "trial-stops")]
fn trial_stops() -> Stops {
    let wanted = std::env::var("RUSTERM_TRIAL_STOP").unwrap_or_default();
    Arc::new(move |step, edge| {
        let mut words = wanted.split(':');
        let side = match edge {
            Edge::Before => "before",
            Edge::After => "after",
            Edge::Noted => return true,
        };
        if words.next() != Some(step.name()) || words.next() != Some(side) {
            return true;
        }
        if words.next() == Some("hold") {
            eprintln!("held at {wanted}");
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // SAFETY: ends the process without running anything of it.
        unsafe { libc::_exit(70) }
    })
}

// ----- `move.json` -----------------------------------------------------------

#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    format: u32,
    step: Step,
    /// The second round, for a Hangar that was opened during the move.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    again: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incoming_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original: Option<Original>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hangard: Option<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<Seen>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unsure: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_accepted: bool,
    /// The bytes of `Shutdown` went out, and no answer says what became of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_unanswered: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    processes: Vec<Entry>,
    /// The checksum of `incoming/next.json`, the file of a second round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_sha256: Option<String>,
    /// The step that `move-back` found, and returns to when it cannot go on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<Step>,
    /// The original of a move that is over, for the way back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Original>,
    /// The checksum of each profile file that this move wrote and that Claude
    /// Code does not only append to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    copied: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sign_in_again: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rush_left: Option<String>,
    /// The folder that the new daemon imports from. Saved with the result of
    /// the stop before anything else: once the daemon is gone, a second stop
    /// cannot see which folder it used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rush_source: Option<PathBuf>,
    /// The stop of the old rush daemon was done and its result is saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rush_done: bool,
    /// The last file that could not be merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unmerged: Option<PathBuf>,
    /// What is still due once the move is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<After>,
    /// The records of the old rush daemon were not taken over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    statistics_lost: bool,
}

impl State {
    fn report(&self) -> Report {
        Report {
            sign_in_again: self.sign_in_again,
            rush_left: self.rush_left.clone(),
            rush_source: self.rush_source.clone(),
            unmerged: self.unmerged.clone().filter(|kept| kept.exists()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Original {
    copy: PathBuf,
    set_aside: PathBuf,
    sha256: String,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Id {
    pid: u32,
    started_us: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Seen {
    id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    pid: u32,
    uid: u32,
    started_us: u64,
    /// As `ps -o lstart` writes it, for a person.
    started: String,
    kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab: Option<String>,
    wait_only: bool,
}

enum Loaded {
    Missing,
    /// Cannot be read, damaged or of a newer format.
    Broken,
    State(Box<State>),
}

/// A stop point of a test or of the trial ended the call.
struct Halt;

type Flow = Result<Screen, Halt>;
type Listener<'a> = dyn FnMut(Progress) + 'a;

/// What step 5 found.
#[derive(Default)]
struct Checked {
    sessions: Vec<Seen>,
    no_id: Vec<String>,
    unsure: Vec<String>,
    unchecked: Option<String>,
    resumable: usize,
    others: usize,
    background: Vec<String>,
    /// The name of the tab of each session.
    names: HashMap<SessionId, String>,
}

/// What became of `Shutdown`.
enum Sent {
    Accepted,
    /// Bytes went out, and the answer is late, broken or missing.
    Unanswered,
    /// No byte went out.
    Nothing(String),
    Refused(String),
}

fn failed_before(reason: impl ToString) -> Screen {
    Screen::FailedBefore {
        reason: reason.to_string(),
    }
}

fn failed_after(reason: impl ToString) -> Screen {
    Screen::FailedAfter {
        reason: reason.to_string(),
    }
}

/// [`Screen::FailedBefore`] after a restore.
fn not_moved(reason: impl ToString, state: &State) -> Screen {
    match &state.unmerged {
        Some(kept) => failed_before(format!("{}. {}", reason.to_string(), unmerged_note(kept))),
        None => failed_before(reason),
    }
}

/// The sessions whose program runs.
fn live(status: &DaemonStatus) -> impl Iterator<Item = &crate::daemon::SessionInfo> {
    status.sessions.iter().filter(|s| s.exit.is_none())
}

fn status_of(found: &Found) -> Option<(u32, &DaemonStatus)> {
    match &found.daemon {
        Daemon::Answers { pid, status } => Some((*pid, status)),
        _ => None,
    }
}

fn daemon_lives(found: &Found) -> bool {
    status_of(found).is_some() || found.cannot_reach_daemon()
}

fn no_sessions() -> DaemonStatus {
    DaemonStatus {
        protocol_version: 1,
        daemon_pid: 0,
        uptime_secs: 0,
        sessions: Vec::new(),
        layout: None,
    }
}

impl Mover {
    pub fn open(env: Env) -> Result<Self, OpenError> {
        let failed = |e: io::Error| OpenError::Failed(e.to_string());
        private_folder(&env.data).map_err(failed)?;
        let path = env.data.join("move.lock");
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(failed)?;
        if lock.try_lock().is_err() {
            let pid = fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            return Err(OpenError::Busy { pid });
        }
        lock.set_len(0)
            .and_then(|()| write!(lock, "{}", std::process::id()))
            .map_err(failed)?;
        Ok(Self {
            env,
            before_move: None,
            _lock: lock,
        })
    }

    /// A start of Rusterm: goes on after an interruption (4.3), or looks for
    /// the old installation. Changes nothing before the user confirmed.
    pub fn start(&mut self, progress: &mut Listener) -> Screen {
        self.resume(progress).unwrap_or(Screen::Normal)
    }

    /// "Stop all and move…": steps 4 and 5.
    pub fn check(&mut self, progress: &mut Listener) -> Screen {
        self.begin(progress).unwrap_or(Screen::Normal)
    }

    /// "Stop N tabs and move": steps 7 to 11.
    pub fn confirm(&mut self, progress: &mut Listener) -> Screen {
        self.confirmed(progress).unwrap_or(Screen::Normal)
    }

    pub fn cancel(&mut self) -> Screen {
        let Loaded::State(mut state) = self.load() else {
            return self.show();
        };
        if state.step != Step::Confirm {
            return self.show();
        }
        if state.again {
            if let Err(error) = self.settle_next(&mut state) {
                return failed_after(error);
            }
            state.step = Step::Commit;
            if let Err(error) = self.save(&state) {
                return failed_after(error);
            }
            let found = self.find();
            let tabs = status_of(&found).map_or(0, |(_, status)| live(status).count());
            return Screen::HangarOpened { tabs };
        }
        if let Err(error) = self.reset() {
            return failed_after(error);
        }
        self.first_screen()
    }

    /// What a start shows now. It only works out the screen: a move goes on
    /// from an explicit press or from the start of the app, never from here.
    fn show(&mut self) -> Screen {
        let state = match self.load() {
            Loaded::Broken => return failed_after("move.json cannot be read"),
            Loaded::Missing => {
                if self.file().exists() {
                    return Screen::Normal;
                }
                if self.leftovers() {
                    return failed_after("move.json is missing");
                }
                return self.first_screen();
            }
            Loaded::State(state) => *state,
        };
        match state.step {
            Step::Idle | Step::Done if self.file().exists() => Screen::Normal,
            Step::Idle | Step::Done => self.first_screen(),
            Step::CopyFile | Step::Check | Step::Confirm | Step::CopyProfiles if !state.again => {
                self.first_screen()
            }
            _ => self.unfinished(&state),
        }
    }

    /// The screen of a move that is under way and is not asked to go on.
    fn unfinished(&self, state: &State) -> Screen {
        let before_the_stop = match state.step {
            Step::SetAside | Step::LastCheck => true,
            Step::StopSend => {
                state.processes.is_empty()
                    && !state.stop_unanswered
                    && !state.stop_accepted
                    && !state.again
            }
            _ => false,
        };
        if before_the_stop {
            return failed_before("the move did not go on");
        }
        let found = self.find();
        if found.processes.is_none() {
            return failed_after("cannot list the processes");
        }
        let table = self.env.machine.list();
        if state
            .processes
            .iter()
            .any(|entry| self.alive(entry, table.as_deref()))
        {
            return Screen::StillStopping;
        }
        if found.window_may_run() || daemon_lives(&found) {
            let tabs = status_of(&found).map_or(0, |(_, status)| live(status).count());
            return Screen::HangarOpened { tabs };
        }
        failed_after("the move did not finish")
    }

    /// The result of the stop of the old rush daemon that is not imported yet.
    /// A next start gives it to `old_rush::start_importing`.
    #[must_use]
    pub fn pending_import(&self) -> Option<OldRush> {
        let Loaded::State(state) = self.load() else {
            return None;
        };
        (state.rush_left.is_some() || state.rush_source.is_some())
            .then(|| saved_rush(state.rush_left.as_deref(), state.rush_source.clone()))
    }

    /// The result of the import is noted: the result of the stop is forgotten.
    ///
    /// # Errors
    ///
    /// `move.json` cannot be written.
    pub fn note_import(&mut self) -> io::Result<()> {
        self.note(false)
    }

    /// The same, and the records of the old daemon were not taken over: the
    /// report says it.
    ///
    /// # Errors
    ///
    /// `move.json` cannot be written.
    pub fn note_lost_import(&mut self) -> io::Result<()> {
        self.note(true)
    }

    fn note(&mut self, lost: bool) -> io::Result<()> {
        let Loaded::State(mut state) = self.load() else {
            return Ok(());
        };
        state.rush_left = None;
        state.rush_source = None;
        state.statistics_lost |= lost;
        self.save(&state)
    }

    /// Whether a start has to show the window of the move. Asks an old program
    /// at most once: the window asks again without holding up anything.
    pub fn needs_window(&self) -> bool {
        // The same answer as the window gives: another one would open Rusterm
        // again and again.
        let anything = || self.screen_of(&self.look()) != Screen::Normal;
        match self.load() {
            Loaded::Broken => true,
            _ if self.leftovers() => true,
            Loaded::Missing => !self.file().exists() && anything(),
            Loaded::State(state) => match state.step {
                Step::Idle | Step::Done if self.file().exists() => {
                    state.after == Some(After::Service)
                }
                Step::Idle | Step::Done => anything(),
                _ => true,
            },
        }
    }

    /// What a screen says beside its own values. Asks an old program once.
    pub fn around(&self) -> Around {
        let found = self.look();
        let running = match status_of(&found) {
            Some((_, status)) => Some(live(status).count()),
            None if daemon_lives(&found) || found.processes.is_none() => None,
            None => Some(0),
        };
        let saved = match &found.file {
            OldFile::Readable { bytes, .. } => serde_json::from_slice::<Saved>(bytes).ok(),
            _ => None,
        };
        let (resumable, others) = saved.as_ref().map_or((0, 0), counts);
        Around {
            running,
            resumable,
            others,
            unanswered: matches!(found.daemon, Daemon::Silent(_))
                .then(|| self.env.answer_limit.as_secs()),
        }
    }

    /// The tabs that the move stops or stopped.
    pub fn moving(&self) -> usize {
        match self.load() {
            Loaded::State(state) => state.sessions.len(),
            _ => 0,
        }
    }

    /// Why `move_back` would refuse now. Changes nothing.
    ///
    /// # Errors
    ///
    /// The refusal of `move_back`.
    pub fn way_back(&self) -> Result<(), Refusal> {
        self.can_go_back().map(|_| ())
    }

    /// The name of the profile `id` in the old file, or in the one of Rusterm.
    pub fn profile_name(&self, id: &str) -> Option<String> {
        let aside = match self.load() {
            Loaded::State(state) => state.original.or(state.previous),
            _ => None,
        };
        let places = [
            Some(self.env.old.file.clone()),
            aside.map(|original| original.copy),
            Some(self.file()),
        ];
        places.into_iter().flatten().find_map(|file| {
            let saved: Saved = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
            std::iter::once(&saved.active)
                .chain(&saved.inactive)
                .find(|desk| desk.profile.id == id)
                .map(|desk| desk.profile.name.clone())
        })
    }

    /// What is due after the move. `None` once the report was seen.
    pub fn after(&self) -> Option<After> {
        match self.load() {
            Loaded::State(state) if state.step == Step::Done && self.file().exists() => state.after,
            _ => None,
        }
    }

    /// # Errors
    ///
    /// `move.json` cannot be written.
    pub fn set_after(&mut self, after: Option<After>) -> io::Result<()> {
        let Loaded::State(mut state) = self.load() else {
            return Ok(());
        };
        state.after = after;
        if after.is_none() {
            state.statistics_lost = false;
        }
        self.save(&state)
    }

    /// What the move has to report, and whether the records of rush were lost.
    pub fn report(&self) -> (Report, bool) {
        match self.load() {
            Loaded::State(state) => (state.report(), state.statistics_lost),
            _ => (Report::default(), false),
        }
    }

    /// When the old tabs were gone.
    pub fn ended(&self) -> Option<SystemTime> {
        match self.load() {
            Loaded::State(state) => state
                .ended_ms
                .map(|ms| UNIX_EPOCH + Duration::from_millis(ms)),
            _ => None,
        }
    }

    /// "Start without them": the file of a first start. Nothing of the old app
    /// changes.
    ///
    /// # Errors
    ///
    /// The file exists or cannot be written.
    pub fn start_without(&mut self) -> io::Result<()> {
        (self.env.fault)()?;
        // Whole or not at all: an unfinished file would be a damaged one.
        let fresh = self.env.data.join(format!("{FILE}.first"));
        let _ = fs::remove_file(&fresh);
        crate::store::write(&fresh, &crate::Rusterm::first_start().saved())?;
        rename_new(&fresh, &self.file())
            .inspect_err(|_| {
                let _ = fs::remove_file(&fresh);
            })
            .and_then(|()| self.sync(&self.env.data))
    }

    /// The conversations of the moved tabs, after [`Screen::Moved`].
    pub fn conversations(&self) -> Vec<Conversation> {
        let Ok(bytes) = fs::read(self.file()) else {
            return Vec::new();
        };
        self.ask(&bytes, self.ended())
    }

    /// All that has to be true before `move_back` changes anything: the state,
    /// and the bytes of the old file.
    fn can_go_back(&self) -> Result<(State, Vec<u8>), Refusal> {
        let state = match self.load() {
            Loaded::State(state) => *state,
            Loaded::Missing => State::default(),
            Loaded::Broken => return Err(Refusal::Failed("move.json cannot be read".into())),
        };
        if self.rusterm_runs() {
            return Err(Refusal::RustermRuns);
        }
        let found = self.find();
        if found.processes.is_none() {
            return Err(Refusal::Failed("cannot list the processes".into()));
        }
        if found.window_may_run() || daemon_lives(&found) {
            let tabs = status_of(&found).map_or_else(Vec::new, |(_, status)| {
                live(status).map(|s| folder_name(&s.folder)).collect()
            });
            return Err(Refusal::HangarRuns { tabs });
        }
        let table = self.env.machine.list();
        if state
            .processes
            .iter()
            .any(|e| self.alive(e, table.as_deref()))
        {
            return Err(Refusal::Failed(
                "programs of the old tabs have not ended".into(),
            ));
        }
        let Some(original) = state.original.clone().or_else(|| state.previous.clone()) else {
            return Err(Refusal::OldFile("nothing was set aside".into()));
        };
        let old = read_checked(&original.set_aside, &original.sha256)
            .or_else(|| read_checked(&original.copy, &original.sha256))
            .ok_or_else(|| Refusal::OldFile("the file that was set aside is lost".into()))?;
        // The file that 0.6.2 wrote since is merged in: its ids are asked too.
        let mut asked = self.ask(&old, None);
        if let Ok(extra) = fs::read(&self.env.old.file) {
            if sha(&extra) != original.sha256 {
                for one in self.ask(&extra, None) {
                    if !asked.iter().any(|c| c.id == one.id) {
                        asked.push(one);
                    }
                }
            }
        }
        let held: Vec<Conversation> = asked
            .into_iter()
            .filter(|c| !matches!(c.answer, Resume::Free { .. }))
            .collect();
        if !held.is_empty() {
            return Err(Refusal::Conversations { held });
        }
        Ok((state, old))
    }

    pub fn move_back(&mut self) -> Result<Returned, Refusal> {
        let (mut state, old) = self.can_go_back()?;
        // What the new file, or the files of a move that did not end, have.
        let known: HashSet<String> = ids_of(&old).into_iter().map(|c| c.id).collect();
        let mut newer: Vec<Conversation> = Vec::new();
        for place in [self.file(), self.incoming_file(), self.next_file()] {
            for one in fs::read(place).map(|own| ids_of(&own)).unwrap_or_default() {
                if !known.contains(&one.id) && !newer.iter().any(|n| n.id == one.id) {
                    newer.push(one);
                }
            }
        }
        // Each is named by the session in which it is now (#281).
        let places = self.places();
        for one in &mut newer {
            let end = Guard::transcripts_of(&places, &one.profile).end_of(&one.id);
            one.answer = end.map_or(Resume::Unknown, |end| Resume::Free { end });
        }
        let failed = |e: io::Error| Refusal::Failed(e.to_string());
        let before = match state.step {
            Step::MoveBack => state.before.unwrap_or(Step::Done),
            step => step,
        };
        state.format = 1;
        state.before = Some(before);
        state.step = Step::MoveBack;
        self.save(&state).map_err(failed)?;
        let mut done = Returned {
            newer,
            unmerged: None,
        };
        if self.point(Step::MoveBack, Edge::Before).is_err() {
            return Ok(done);
        }
        if let Err(error) = self.put_own_files_aside() {
            state.step = before;
            state.before = None;
            let _ = self.save(&state);
            return Err(failed(error));
        }
        if self.point(Step::MoveBack, Edge::Noted).is_err() {
            return Ok(done);
        }
        match self.restore(&mut state) {
            Ok(None) => {}
            Ok(Some(Screen::FailedBefore { reason } | Screen::FailedAfter { reason })) => {
                return Err(Refusal::Failed(reason))
            }
            Ok(Some(_)) => return Err(Refusal::Failed("the old app is open".into())),
            Err(Halt) => return Ok(done),
        }
        let _ = self.point(Step::MoveBack, Edge::After);
        done.unmerged = state.unmerged;
        Ok(done)
    }

    /// Rusterm's file and the files of a move that did not end get a name that
    /// says where they went. A file that is not there is not an error.
    fn put_own_files_aside(&self) -> io::Result<()> {
        let cli = self.env.old_cli();
        let places = [
            (self.file(), format!("{FILE}.returned-to-{cli}")),
            (
                self.incoming_file(),
                format!("{FILE}.incoming-returned-to-{cli}"),
            ),
            (self.next_file(), format!("{FILE}.next-returned-to-{cli}")),
        ];
        for (place, name) in places {
            if fs::symlink_metadata(&place).is_ok() {
                self.rename(&place, &free_name(&self.env.data.join(name)))?;
            }
        }
        Ok(())
    }

    /// The name that `move_in` gives to the file of Rusterm. It stays the same
    /// until it is used, so that the question can say it.
    pub fn set_aside_name(&mut self) -> PathBuf {
        if let Some(name) = &self.before_move {
            return name.clone();
        }
        let name = format!("{FILE}.before-move-{}", self.millis() / 1000);
        let name = free_name(&self.env.data.join(name));
        self.before_move = Some(name.clone());
        name
    }

    pub fn move_in(&mut self, confirmed: bool) -> Result<(), Refusal> {
        if self.rusterm_runs() {
            return Err(Refusal::RustermRuns);
        }
        if self.under_way() {
            return Err(Refusal::Failed("a move is under way".into()));
        }
        let found = self.find();
        if !matches!(found.file, OldFile::Readable { .. }) {
            return Err(Refusal::OldFile("it is missing or cannot be read".into()));
        }
        let failed = |e: io::Error| Refusal::Failed(e.to_string());
        if self.file().exists() {
            if !confirmed {
                return Err(Refusal::NotConfirmed);
            }
            let state = State {
                step: Step::MoveIn,
                ..self.fresh()
            };
            self.save(&state).map_err(failed)?;
            if self.point(Step::MoveIn, Edge::Before).is_err() {
                return Ok(());
            }
            let name = self.set_aside_name();
            self.before_move = None;
            // Never over a file: the rename fails when the name is taken.
            self.rename(&self.file(), &name).map_err(failed)?;
            if self.point(Step::MoveIn, Edge::After).is_err() {
                return Ok(());
            }
        }
        self.reset().map_err(failed)
    }

    // ----- places --------------------------------------------------------

    fn file(&self) -> PathBuf {
        self.env.data.join(FILE)
    }
    fn incoming(&self) -> PathBuf {
        self.env.data.join("incoming")
    }
    fn incoming_file(&self) -> PathBuf {
        self.incoming().join(FILE)
    }
    fn next_file(&self) -> PathBuf {
        self.incoming().join("next.json")
    }

    // ----- state ---------------------------------------------------------

    fn load(&self) -> Loaded {
        load(&self.env.data)
    }

    fn save(&self, state: &State) -> io::Result<()> {
        (self.env.fault)()?;
        crate::store::replace(
            &self.env.data.join("move.json"),
            &serde_json::to_vec_pretty(state)?,
        )
    }

    /// A rename that never replaces a file.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        (self.env.fault)()?;
        rename_new(from, to)
    }

    fn sync(&self, folder: &Path) -> io::Result<()> {
        (self.env.fault)()?;
        sync_folder(folder)
    }

    /// The original of the last move, for the way back, when no move is under
    /// way.
    fn carried(&self) -> Option<Original> {
        match self.load() {
            Loaded::State(state) => match state.step {
                Step::Idle | Step::Done | Step::MoveIn => state.original.or(state.previous),
                _ => state.previous,
            },
            _ => None,
        }
    }

    /// A state with no marks of what ended. It keeps the way back, the result
    /// of the rush stop until its import is noted, and the file that could not
    /// be merged.
    fn fresh(&self) -> State {
        let mut state = State {
            format: 1,
            previous: self.carried(),
            ..State::default()
        };
        if let Loaded::State(old) = self.load() {
            state.rush_left = old.rush_left;
            state.rush_source = old.rush_source;
            state.unmerged = old.unmerged;
        }
        state
    }

    /// Back to the start.
    fn reset(&self) -> io::Result<()> {
        let state = self.fresh();
        // An old state left behind is looked at again, and recovery decides by
        // what it finds. Nobody says "done" when this did not work.
        self.save(&state)
    }

    fn point(&self, step: Step, edge: Edge) -> Result<(), Halt> {
        (self.env.stops)(step, edge).then_some(()).ok_or(Halt)
    }

    /// Writes the step before its action begins.
    fn enter(
        &self,
        state: &mut State,
        step: Step,
        progress: &mut Listener,
    ) -> Result<io::Result<()>, Halt> {
        state.format = 1;
        state.step = step;
        if let Err(error) = self.save(state) {
            return Ok(Err(error));
        }
        progress(Progress { step });
        self.point(step, Edge::Before)?;
        Ok(Ok(()))
    }

    fn millis(&self) -> u64 {
        let since = self.env.clock.now().duration_since(UNIX_EPOCH);
        since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    // ----- looking -------------------------------------------------------

    /// One look, that asks an old program once.
    fn look(&self) -> Found {
        old_install::find(
            &self.env.old,
            self.env.machine.as_ref(),
            self.env.answer_wait,
        )
    }

    /// What is there. A late answer is asked again for a limited time.
    fn find(&self) -> Found {
        let mut waited = Duration::ZERO;
        loop {
            let found = self.look();
            if !matches!(found.daemon, Daemon::Silent(_)) || waited >= self.env.answer_limit {
                return found;
            }
            self.env.clock.sleep(AGAIN);
            waited += self.env.answer_wait + AGAIN;
        }
    }

    fn started(&self, pid: u32) -> Option<u64> {
        let all = self.env.machine.list()?;
        all.iter().find(|p| p.pid == pid).map(|p| p.started_us)
    }

    fn rusterm_runs(&self) -> bool {
        if UnixStream::connect(&self.env.daemon_socket).is_ok()
            || UnixStream::connect(&self.env.control_socket).is_ok()
        {
            return true;
        }
        let machine = &self.env.machine;
        machine.list().into_iter().flatten().any(|p| {
            p.uid == self.env.old.uid
                && p.pid != std::process::id()
                && machine
                    .program(p.pid)
                    .is_some_and(|f| f.file_name() == Some(OsStr::new(&self.env.program)))
                && machine.args(p.pid).is_none_or(|args| {
                    matches!(args.get(1).map(String::as_str), None | Some("daemon"))
                })
        })
    }

    /// Something of a move is left, and nothing says what: no file of Rusterm,
    /// and a set-aside file with no old file beside it (with no `move.json`
    /// also `incoming/` or `original/`).
    fn leftovers(&self) -> bool {
        if self.file().exists() {
            return false;
        }
        let folder = self.env.old.file.parent().unwrap_or(Path::new("."));
        let aside = !self.env.old.file.exists()
            && fs::read_dir(folder)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&self.env.old.set_aside_name)
                });
        match self.load() {
            Loaded::Missing => {
                aside || self.incoming().exists() || self.env.data.join("original").exists()
            }
            // After `done` or `idle` a file of Rusterm that was deleted by hand
            // is an ordinary start.
            Loaded::State(_) | Loaded::Broken => false,
        }
    }

    /// From the moment the old file is set aside until it is restored or the
    /// commit is done: `incoming/` is not deleted, nothing is copied anew and
    /// there is no first screen. A state that cannot be read counts too. Every
    /// entry asks this one question.
    pub(crate) fn under_way(&self) -> bool {
        match self.load() {
            Loaded::Broken => true,
            Loaded::Missing => self.leftovers(),
            Loaded::State(state) => {
                (state.original.is_some() && !matches!(state.step, Step::Done | Step::Idle))
                    || self.leftovers()
            }
        }
    }

    fn first_screen(&self) -> Screen {
        if self.under_way() {
            return failed_after("a move is under way");
        }
        self.screen_of(&self.find())
    }

    fn screen_of(&self, found: &Found) -> Screen {
        if matches!(found.daemon, Daemon::NotOurs(_))
            || matches!(found.control, old_install::Control::NotOurs(_))
        {
            return Screen::CannotReach;
        }
        if !found.anything() {
            return Screen::Normal;
        }
        if found.cannot_reach_daemon() || found.processes.is_none() {
            return Screen::CannotReach;
        }
        let status = status_of(found).map(|(_, status)| status);
        let mut tabs = status.map_or(0, |status| live(status).count());
        let document = match &found.file {
            OldFile::Readable { document, .. } => document,
            OldFile::Missing if tabs > 0 => return Screen::FileMissing,
            OldFile::Missing => return Screen::Normal,
            _ => return Screen::FileUnreadable,
        };
        let open = found.window_may_run();
        let mut window = if open { Window::Open } else { Window::Closed };
        if open && status.is_none() {
            window = Window::OpenRunsTabs;
            tabs = old_install::match_tabs(document, &no_sessions())
                .unmatched_tabs
                .len();
        }
        if tabs > 0 {
            Screen::Found { tabs, window }
        } else {
            Screen::FoundNoTabs { window_open: open }
        }
    }

    // ----- going on ------------------------------------------------------

    fn resume(&mut self, progress: &mut Listener) -> Flow {
        let mut state = match self.load() {
            Loaded::Broken => return Ok(failed_after("move.json cannot be read")),
            Loaded::Missing => {
                if self.file().exists() {
                    return Ok(Screen::Normal);
                }
                if self.leftovers() {
                    return Ok(failed_after("move.json is missing"));
                }
                return Ok(self.first_screen());
            }
            Loaded::State(state) => *state,
        };
        match state.step {
            Step::Idle | Step::Done if self.file().exists() => Ok(Screen::Normal),
            Step::Idle => Ok(self.first_screen()),
            Step::Done => {
                if let Err(error) = self.reset() {
                    return Ok(failed_after(error));
                }
                Ok(self.first_screen())
            }
            Step::CopyFile | Step::Check | Step::Confirm | Step::CopyProfiles if !state.again => {
                if let Err(error) = self.reset() {
                    return Ok(failed_after(error));
                }
                Ok(self.first_screen())
            }
            Step::CopyFile | Step::Check | Step::Confirm | Step::CopyProfiles => {
                self.back_to_commit(&mut state, progress)
            }
            Step::SetAside | Step::LastCheck => self.not_stopped(&mut state, progress),
            Step::StopSend if state.processes.is_empty() => self.not_stopped(&mut state, progress),
            Step::StopSend | Step::StopWait => self.recover_stop(&mut state, progress),
            Step::StopRush => self.stop_rush(&mut state, progress),
            Step::Commit => self.commit(&mut state, true, progress),
            Step::Restore => match self.restore(&mut state)? {
                Some(screen) => Ok(screen),
                None => Ok(self.first_screen()),
            },
            Step::MoveBack if self.file().exists() => {
                // Nothing was done yet: back to the step before.
                state.step = state.before.take().unwrap_or(Step::Done);
                if let Err(error) = self.save(&state) {
                    return Ok(failed_after(error));
                }
                self.resume(progress)
            }
            Step::MoveBack => {
                if let Err(error) = self.put_own_files_aside() {
                    return Ok(failed_after(error));
                }
                match self.restore(&mut state)? {
                    Some(screen) => Ok(screen),
                    None => Ok(self.first_screen()),
                }
            }
            Step::MoveIn => {
                let kept = self.file().exists();
                if let Err(error) = self.reset() {
                    return Ok(failed_after(error));
                }
                Ok(if kept {
                    Screen::Normal
                } else {
                    self.first_screen()
                })
            }
        }
    }

    /// The second round ends before its stop: the commit looks again.
    fn back_to_commit(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if let Err(error) = self.settle_next(state) {
            return Ok(failed_after(error));
        }
        self.commit(state, true, progress)
    }

    /// The file of a second round that ends before its stop. Its tabs are kept
    /// when it is whole and its hangard is gone: nobody can ask the hangard
    /// again. Otherwise the commit asks again and the file is made anew.
    fn settle_next(&self, state: &mut State) -> io::Result<()> {
        let next = self.next_file();
        if !next.exists() {
            return Ok(());
        }
        let whole = state.next_sha256.is_some() && state.next_sha256 == sha_file(&next);
        let gone = self.env.machine.list().is_some()
            && state
                .hangard
                .is_none_or(|id| self.started(id.pid) != Some(id.started_us));
        if whole && gone {
            self.take_next(state)
        } else {
            let _ = fs::remove_file(next);
            Ok(())
        }
    }

    /// `next.json` takes the place of `incoming/workspaces.json`. The rename is
    /// first: a crash between the two leaves a file that the commit knows.
    fn take_next(&self, state: &mut State) -> io::Result<()> {
        let next = self.next_file();
        if !next.exists() {
            return Ok(());
        }
        let sum = sha_file(&next);
        if sum.is_none() || sum != state.next_sha256 {
            let _ = fs::remove_file(&next);
            return Ok(());
        }
        (self.env.fault)()?;
        fs::rename(&next, self.incoming_file())?;
        state.incoming_sha256 = sum;
        self.save(state)
    }

    /// What a file at the old place adds to `incoming/`.
    fn merged_with_old_place(&self, incoming: &[u8]) -> Added {
        let Some(theirs) = fs::read(&self.env.old.file)
            .ok()
            .and_then(|bytes| parse(&bytes))
        else {
            return Added::Nothing;
        };
        let Some(ours) = parse(incoming) else {
            return Added::Nothing;
        };
        let mut both = ours.clone();
        merge(&mut both, &theirs, true);
        if both == ours {
            return Added::Nothing;
        }
        if ours.valid() && !both.valid() {
            // The base stays as it is; the file at the old place stays where it is.
            return Added::NotValid;
        }
        Added::Merged(Box::new(both))
    }

    /// What the second round starts from: `incoming/workspaces.json`, with what
    /// a file at the old place has more.
    fn round_source(&self) -> Result<Vec<u8>, String> {
        let bytes = fs::read(self.incoming_file()).map_err(|e| e.to_string())?;
        match self.merged_with_old_place(&bytes) {
            Added::Merged(merged) => serde_json::to_vec_pretty(&merged).map_err(|e| e.to_string()),
            Added::Nothing | Added::NotValid => Ok(bytes),
        }
    }

    /// Interrupted before "stop sent" was written.
    fn not_stopped(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if state.again {
            return self.back_to_commit(state, progress);
        }
        let renamed = state
            .original
            .as_ref()
            .is_some_and(|original| original.set_aside.exists() || !self.env.old.file.exists());
        if !renamed {
            let _ = self.reset();
            return Ok(self.first_screen());
        }
        let found = self.find();
        if found.processes.is_none() {
            return Ok(failed_before("cannot list the processes"));
        }
        if found.window_may_run() {
            return Ok(window_is_open(&found));
        }
        if daemon_lives(&found) {
            return match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => Ok(self.first_screen()),
            };
        }
        self.stop_rush(state, progress)
    }

    fn recover_stop(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if self.env.machine.list().is_none() {
            return Ok(failed_after("cannot list the processes"));
        }
        let recorded = state.hangard;
        let alive = recorded.is_some_and(|id| self.started(id.pid) == Some(id.started_us));
        // The bytes went out and nobody knows what became of them: it may be
        // stopping, so nothing is restored and nothing is signalled.
        if alive && state.stop_unanswered && !state.stop_accepted {
            return self.stop_wait(state, progress);
        }
        if alive && !state.stop_accepted {
            let found = self.find();
            let all_there = status_of(&found).is_some_and(|(pid, status)| {
                recorded.is_some_and(|id| id.pid == pid)
                    && state
                        .sessions
                        .iter()
                        .all(|seen| live(status).any(|s| s.id == seen.id))
            });
            if !all_there {
                return Ok(failed_after(
                    "the background program did not say what it did",
                ));
            }
            if state.again {
                state.processes.clear();
                return self.back_to_commit(state, progress);
            }
            return match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => Ok(self.first_screen()),
            };
        }
        self.stop_wait(state, progress)
    }

    // ----- steps 4 to 6 --------------------------------------------------

    fn begin(&mut self, progress: &mut Listener) -> Flow {
        match self.load() {
            Loaded::Missing if !self.leftovers() => {}
            Loaded::State(state)
                if (matches!(state.step, Step::Idle | Step::Done)
                    || (state.step == Step::Confirm && !state.again))
                    && !self.leftovers() => {}
            _ => return self.resume(progress),
        }
        if let Err(error) = self.reset() {
            return Ok(failed_before(error));
        }
        let screen = self.first_screen();
        if !matches!(
            screen,
            Screen::Found {
                window: Window::Closed,
                ..
            } | Screen::FoundNoTabs { window_open: false }
        ) {
            return Ok(screen);
        }
        self.copy_and_check(false, progress)
    }

    fn copy_and_check(&mut self, changed: bool, progress: &mut Listener) -> Flow {
        if self.under_way() {
            return Ok(failed_after("a move is under way"));
        }
        let mut state = State {
            previous: None,
            ..self.fresh()
        };
        if let Err(error) = self.enter(&mut state, Step::CopyFile, progress)? {
            return Ok(failed_before(error));
        }
        let found = self.find();
        let OldFile::Readable { bytes, .. } = &found.file else {
            let _ = self.reset();
            return Ok(Screen::FileUnreadable);
        };
        if daemon_lives(&found) && status_of(&found).is_none() {
            let _ = self.reset();
            return Ok(Screen::CannotReach);
        }
        state.hangard = status_of(&found).map(|(pid, _)| Id {
            pid,
            started_us: self.started(pid).unwrap_or(0),
        });
        state.source_sha256 = Some(sha(bytes));
        // The one place that deletes `incoming/`, and only in the first round
        // with no file set aside.
        let _ = fs::remove_dir_all(self.incoming());
        if let Err(error) = private_folder(&self.incoming()) {
            let _ = self.reset();
            return Ok(failed_before(error));
        }
        self.point(Step::CopyFile, Edge::After)?;

        if let Err(error) = self.enter(&mut state, Step::Check, progress)? {
            return Ok(failed_before(error));
        }
        let status = status_of(&found).map(|(_, status)| status.clone());
        let status = status.unwrap_or_else(no_sessions);
        let checked = match self.prepare(bytes, &status, false, &self.incoming_file()) {
            Ok(checked) => checked,
            Err(error) => {
                let _ = self.reset();
                return Ok(failed_before(error));
            }
        };
        state.incoming_sha256 = sha_file(&self.incoming_file());
        self.point(Step::Check, Edge::After)?;
        self.ask_to_confirm(&mut state, checked, changed, progress)
    }

    /// Steps 5 and 6 of the second round: the tabs of the new hangard are added
    /// to a new file beside the one of the first round.
    fn check_again(
        &mut self,
        state: &mut State,
        pid: u32,
        status: &DaemonStatus,
        changed: bool,
        progress: &mut Listener,
    ) -> Flow {
        state.again = true;
        // The Hangar that was opened may have started a daemon of its own.
        state.rush_done = false;
        state.processes.clear();
        state.stop_accepted = false;
        state.hangard = Some(Id {
            pid,
            started_us: self.started(pid).unwrap_or(0),
        });
        if let Err(error) = self.enter(state, Step::Check, progress)? {
            return Ok(failed_after(error));
        }
        let checked = self
            .round_source()
            .and_then(|bytes| self.prepare(&bytes, status, true, &self.next_file()));
        let checked = match checked {
            Ok(checked) => checked,
            Err(error) => return Ok(failed_after(error)),
        };
        state.next_sha256 = sha_file(&self.next_file());
        self.point(Step::Check, Edge::After)?;
        self.ask_to_confirm(state, checked, changed, progress)
    }

    fn ask_to_confirm(
        &mut self,
        state: &mut State,
        checked: Checked,
        changed: bool,
        progress: &mut Listener,
    ) -> Flow {
        state.sessions = checked.sessions;
        state.unsure = checked.unsure.clone();
        if let Err(error) = self.enter(state, Step::Confirm, progress)? {
            return Ok(failed_before(error));
        }
        self.point(Step::Confirm, Edge::After)?;
        Ok(Screen::Confirm(Confirmation {
            tabs: state.sessions.len(),
            changed,
            no_id: checked.no_id,
            unsure: checked.unsure,
            unchecked: checked.unchecked,
            resumable: checked.resumable,
            others: checked.others,
            background: checked.background,
        }))
    }

    /// Writes into `target` the document with the tabs of `status` and the ids
    /// that the check finds. In the second round every session is a new tab.
    fn prepare(
        &self,
        source: &[u8],
        status: &DaemonStatus,
        all_new: bool,
        target: &Path,
    ) -> Result<Checked, String> {
        let text = |e: &dyn std::fmt::Display| e.to_string();
        let document: serde_json::Value = serde_json::from_slice(source).map_err(|e| text(&e))?;
        let mut saved: Saved = serde_json::from_slice(source).map_err(|e| text(&e))?;
        let mut already: HashMap<SessionId, (usize, usize, usize)> = HashMap::new();
        let matching = if all_new {
            // A session whose tab is in the file already is that tab, not a new
            // one.
            let have: HashMap<&str, (usize, usize, usize)> = tabs(&saved)
                .filter_map(|(at, tab)| {
                    Some((tab.tab_id.as_deref()?, (at.desk, at.workspace, at.tab)))
                })
                .collect();
            let mut matching = old_install::Matching::default();
            for s in live(status) {
                match s.tab_id.as_deref().and_then(|id| have.get(id)) {
                    Some(at) => {
                        already.insert(s.id, *at);
                    }
                    None => matching.new_tabs.push(old_install::Added {
                        session: s.id,
                        profile: s.binding.profile_id.clone(),
                        workspace: s.workspace.clone(),
                        folder: s.folder.clone(),
                    }),
                }
            }
            matching
        } else {
            old_install::match_tabs(&document, status)
        };
        let mut places: HashMap<SessionId, (usize, usize, usize)> = matching
            .matched
            .iter()
            .map(|m| (m.session, (m.tab.desk, m.tab.workspace, m.tab.tab)))
            .collect();
        places.extend(already);
        for added in &matching.new_tabs {
            let info = status.sessions.iter().find(|s| s.id == added.session);
            places.insert(added.session, add_tab(&mut saved, added, info));
        }
        let before: HashMap<TabRef, String> = tabs(&saved)
            .filter_map(|(at, tab)| Some((at, tab.claude_session_id.clone()?)))
            .collect();
        (self.env.fault)().map_err(|e| text(&e))?;
        crate::store::write(target, &saved).map_err(|e| text(&e))?;

        let machine = Arc::clone(&self.env.machine);
        let table: Vec<(u32, u32)> = machine
            .list()
            .ok_or("cannot list the processes")?
            .iter()
            .map(|p| (p.pid, p.ppid))
            .collect();
        let sessions_dir = |binding: &crate::profiles::Binding| {
            Some(if binding.profile_id == crate::profiles::DEFAULT {
                self.env.home.join(".claude/sessions")
            } else {
                // Old tabs write below the old profile folder.
                self.env.home.join(format!(
                    ".{}/profiles/{}/claude/sessions",
                    OLD.cli, binding.profile_id
                ))
            })
        };
        let asked = Arc::clone(&machine);
        let start = move |pid| i64::try_from(asked.start(pid)? / 1_000_000).ok();
        let result = save_move_ids(
            status,
            target,
            &|_| places.clone(),
            &sessions_dir,
            Arc::new(move || table.clone()),
            &|pid| machine.args(pid).unwrap_or_default(),
            Arc::new(start),
        );
        let (no_id, unchecked) = match result {
            Ok(missing) => (missing, None),
            Err(reason) => (Vec::new(), Some(reason)),
        };

        let bytes = fs::read(target).map_err(|e| text(&e))?;
        let mut saved: Saved = serde_json::from_slice(&bytes).map_err(|e| text(&e))?;
        let shown: HashSet<String> = tabs(&saved)
            .filter_map(|(_, tab)| tab.claude_session_id.clone())
            .collect();
        let unmatched: HashSet<TabRef> = matching.unmatched_tabs.iter().copied().collect();
        let mut unsure = Vec::new();
        // An id that has no place left goes to a tab of its own.
        let mut displaced: Vec<(TabRef, String, SavedTab)> = Vec::new();
        for (at, tab) in tabs_mut(&mut saved) {
            // An id that the check replaced and that runs nowhere else waits.
            if let Some(was) = before.get(&at) {
                if tab.claude_session_id.as_ref() != Some(was) && !shown.contains(was) {
                    match &tab.waiting_claude_session_id {
                        None => tab.waiting_claude_session_id = Some(was.clone()),
                        Some(waiting) if waiting != was => {
                            displaced.push((at, was.clone(), tab.clone()));
                        }
                        Some(_) => {}
                    }
                }
            }
            if unmatched.contains(&at) {
                if let Some(id) = tab.claude_session_id.take() {
                    // Without a hangard no tab runs that could be listed.
                    if status.daemon_pid != 0 {
                        unsure.push(tab_name(tab));
                    }
                    match &tab.waiting_claude_session_id {
                        None => tab.waiting_claude_session_id = Some(id),
                        Some(waiting) if *waiting != id => {
                            displaced.push((at, id, tab.clone()));
                        }
                        Some(_) => {}
                    }
                }
            } else if tab.waiting_claude_session_id.is_none() {
                tab.waiting_claude_session_id = tab.claude_session_id.clone();
            }
        }
        for (at, id, proto) in displaced {
            push_displaced(&mut saved, at, &id, proto);
        }
        if !saved.valid() {
            return Err("the copy would not be accepted".into());
        }
        (self.env.fault)().map_err(|e| text(&e))?;
        crate::store::write(target, &saved).map_err(|e| text(&e))?;
        let back = fs::read(target).map_err(|e| text(&e))?;
        if serde_json::from_slice::<Saved>(&back).ok().as_ref() != Some(&saved) {
            return Err("the copy is different from the original".into());
        }

        let mut checked = Checked {
            no_id,
            unsure,
            unchecked,
            background: self.in_background(&saved),
            ..Checked::default()
        };
        (checked.resumable, checked.others) = counts(&saved);
        for info in live(status) {
            let tab = places.get(&info.id).and_then(|&(d, w, t)| {
                tabs(&saved).find(|(at, _)| (at.desk, at.workspace, at.tab) == (d, w, t))
            });
            checked.sessions.push(Seen {
                id: info.id,
                claude: tab.and_then(|(_, tab)| tab.claude_session_id.clone()),
            });
            if let Some((_, tab)) = tab {
                checked.names.insert(info.id, tab_name(tab));
            }
        }
        checked.sessions.sort_by_key(|seen| seen.id);
        Ok(checked)
    }

    // ----- steps 7 to 11 -------------------------------------------------

    fn confirmed(&mut self, progress: &mut Listener) -> Flow {
        let mut state = match self.load() {
            Loaded::State(state) if state.step == Step::Confirm => *state,
            _ => return self.resume(progress),
        };
        if !state.again {
            if let Some(screen) = self.copy_step(&mut state, progress)? {
                return Ok(screen);
            }
            if let Some(screen) = self.set_aside(&mut state, progress)? {
                return Ok(screen);
            }
        }
        self.last_check(&mut state, progress)
    }

    fn copy_step(
        &mut self,
        state: &mut State,
        progress: &mut Listener,
    ) -> Result<Option<Screen>, Halt> {
        if let Err(error) = self.enter(state, Step::CopyProfiles, progress)? {
            return Ok(Some(failed_before(error)));
        }
        if let Err(error) = self.copy_profiles(state, true) {
            let _ = self.reset();
            return Ok(Some(failed_before(error)));
        }
        self.point(Step::CopyProfiles, Edge::After)?;
        Ok(None)
    }

    fn set_aside(
        &mut self,
        state: &mut State,
        progress: &mut Listener,
    ) -> Result<Option<Screen>, Halt> {
        if let Err(error) = self.enter(state, Step::SetAside, progress)? {
            return Ok(Some(failed_before(error)));
        }
        // A window that is open now has the complete file in its memory, and
        // writes it again when the user goes on.
        let found = self.find();
        if found.processes.is_none() || found.window_may_run() {
            let _ = self.reset();
            return Ok(Some(self.first_screen()));
        }
        let bytes = fs::read(&self.env.old.file).unwrap_or_default();
        if state.source_sha256.as_deref() != Some(sha(&bytes).as_str()) {
            // It was written after step 4: all again.
            let _ = self.reset();
            return Ok(Some(self.first_screen()));
        }
        let copy = || -> io::Result<PathBuf> {
            (self.env.fault)()?;
            let folder = self.env.data.join("original");
            private_folder(&folder)?;
            let copy = free_name(&folder.join(format!("workspaces-{}.json", self.millis())));
            write_new(&copy, &bytes)?;
            if fs::read(&copy)? != bytes {
                return Err(io::Error::other("the copy is different from the original"));
            }
            self.sync(&folder)?;
            Ok(copy)
        };
        let copy = match copy() {
            Ok(copy) => copy,
            Err(error) => {
                let _ = self.reset();
                return Ok(Some(failed_before(error)));
            }
        };
        let folder = self.env.old.file.parent().unwrap_or(Path::new("."));
        let set_aside = free_name(&folder.join(&self.env.old.set_aside_name));
        state.original = Some(Original {
            copy,
            set_aside: set_aside.clone(),
            sha256: sha(&bytes),
        });
        if let Err(error) = self.save(state) {
            let _ = self.reset();
            return Ok(Some(failed_before(error)));
        }
        self.point(Step::SetAside, Edge::Noted)?;
        if let Err(error) = self.rename(&self.env.old.file, &set_aside) {
            // Nothing was renamed.
            let _ = self.reset();
            return Ok(Some(failed_before(error)));
        }
        if let Err(error) = self.sync(folder) {
            // The rename worked: the file is aside, and the state says so.
            return Ok(Some(match self.restore(state)? {
                Some(screen) => screen,
                None => not_moved(error, state),
            }));
        }
        // A window that wrote between the read and the rename.
        if read_checked(&set_aside, &sha(&bytes)).is_none() {
            if !self.env.old.file.exists() {
                let back = self
                    .rename(&set_aside, &self.env.old.file)
                    .and_then(|()| self.sync(folder));
                if let Err(error) = back {
                    return Ok(Some(failed_after(error)));
                }
                let _ = self.reset();
                return Ok(Some(self.first_screen()));
            }
            return Ok(Some(failed_after(
                "the old file changed while it was set aside",
            )));
        }
        self.point(Step::SetAside, Edge::After)?;
        Ok(None)
    }

    /// Step 9a.
    fn last_check(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if let Err(error) = self.enter(state, Step::LastCheck, progress)? {
            return self.not_sent(state, error.to_string(), progress);
        }
        let found = self.find();
        if found.processes.is_none() {
            // A window cannot be ruled out: the file stays aside.
            return Ok(failed_before("cannot list the processes"));
        }
        if found.window_may_run() {
            if state.again {
                return self.back_to_commit(state, progress);
            }
            return Ok(window_is_open(&found));
        }
        // Rule 2 of 4.1: it is seen before the stop, not after it.
        if self.file().exists() {
            if state.again {
                return self.back_to_commit(state, progress);
            }
            return match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => Ok(Screen::OwnFileAppeared),
            };
        }
        enum Difference {
            None,
            /// Another background program, or none.
            Other,
            Tabs(u32, Box<DaemonStatus>),
            NoAnswer,
        }
        let difference = match (state.hangard, status_of(&found)) {
            (None, None) if !found.cannot_reach_daemon() => Difference::None,
            (None, _) => Difference::Other,
            (Some(recorded), Some((pid, status))) => {
                if pid != recorded.pid || self.started(pid) != Some(recorded.started_us) {
                    Difference::Other
                } else {
                    let scratch = self.incoming().join("last.json");
                    let source = if state.again {
                        self.incoming_file()
                    } else {
                        state
                            .original
                            .as_ref()
                            .map(|o| o.set_aside.clone())
                            .unwrap_or_default()
                    };
                    let now = fs::read(source)
                        .map_err(|e| e.to_string())
                        .and_then(|bytes| self.prepare(&bytes, status, state.again, &scratch));
                    let _ = fs::remove_file(scratch);
                    match now {
                        Ok(now) if now.sessions == state.sessions && now.unsure == state.unsure => {
                            Difference::None
                        }
                        _ => Difference::Tabs(pid, Box::new(status.clone())),
                    }
                }
            }
            (Some(_), None) if found.cannot_reach_daemon() => Difference::NoAnswer,
            (Some(_), None) => Difference::Other,
        };
        match difference {
            Difference::None => {
                self.point(Step::LastCheck, Edge::After)?;
                self.stop_send(state, progress)
            }
            Difference::Tabs(pid, status) if state.again => {
                let _ = fs::remove_file(self.next_file());
                self.check_again(state, pid, &status, true, progress)
            }
            _ if state.again => self.back_to_commit(state, progress),
            Difference::Tabs(..) => match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => self.copy_and_check(true, progress),
            },
            Difference::Other => match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => Ok(self.first_screen()),
            },
            Difference::NoAnswer => match self.restore(state)? {
                Some(screen) => Ok(screen),
                None => Ok(not_moved("the background program does not answer", state)),
            },
        }
    }

    /// Nothing was stopped, and nothing will be in this call.
    fn not_sent(&mut self, state: &mut State, reason: String, _: &mut Listener) -> Flow {
        if state.again {
            let _ = self.settle_next(state);
            state.processes.clear();
            state.step = Step::Commit;
            let _ = self.save(state);
            return Ok(failed_after(reason));
        }
        match self.restore(state)? {
            Some(screen) => Ok(screen),
            None => Ok(not_moved(reason, state)),
        }
    }

    /// Step 9b: the list is on the disk before `Shutdown` goes out.
    fn stop_send(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if state.hangard.is_none() {
            if state.again {
                if let Err(error) = self.take_next(state) {
                    return Ok(failed_after(error));
                }
            }
            return self.stop_rush(state, progress);
        }
        if let Err(error) = self.enter(state, Step::StopSend, progress)? {
            return self.not_sent(state, error.to_string(), progress);
        }
        let found = self.find();
        let recorded = state.hangard.map(|id| (id.pid, Some(id.started_us)));
        let listed = status_of(&found)
            .filter(|&(pid, _)| recorded == Some((pid, self.started(pid))))
            .ok_or_else(|| "the background program does not answer".to_owned())
            .and_then(|(pid, status)| {
                old_install::stop_list(&self.env.old, pid, status, self.env.machine.as_ref())
            });
        let listed = match listed {
            Ok(listed) => listed,
            Err(reason) => return self.not_sent(state, reason, progress),
        };
        let names = self.names_of_sessions(state, &found);
        state.processes = listed
            .processes
            .into_iter()
            .map(|p| Entry {
                pid: p.pid,
                uid: p.uid,
                started_us: p.started_us,
                started: old_install::ps_time(p.started_us),
                kind: p.kind,
                session: p.session,
                tab: p.session.and_then(|id| names.get(&id).cloned()),
                wait_only: p.wait_only,
            })
            .collect();
        state.stop_accepted = false;
        state.stop_unanswered = false;
        if let Err(error) = self.save(state) {
            state.processes.clear();
            return self.not_sent(state, error.to_string(), progress);
        }
        let pid = state.hangard.map_or(0, |id| id.pid);
        // As soon as the bytes are out it is noted: a crash while the answer
        // is awaited must not restore the file.
        let mut out = state.clone();
        out.stop_unanswered = true;
        let sent = self.shutdown(&mut || {
            let _ = self.save(&out);
        });
        state.stop_unanswered = matches!(sent, Sent::Unanswered | Sent::Accepted);
        match sent {
            Sent::Accepted => {
                state.stop_unanswered = false;
                state.stop_accepted = true;
                // Without this note the next start waits for a gone hangard.
                let _ = self.save(state);
            }
            Sent::Unanswered => {}
            Sent::Nothing(reason) if self.started(pid).is_some() => {
                state.processes.clear();
                state.stop_unanswered = false;
                return self.not_sent(state, reason, progress);
            }
            Sent::Nothing(_) => {}
            Sent::Refused(reason) => {
                state.processes.clear();
                state.stop_unanswered = false;
                return self.not_sent(state, reason, progress);
            }
        }
        self.point(Step::StopSend, Edge::After)?;
        self.stop_wait(state, progress)
    }

    fn shutdown(&self, written: &mut dyn FnMut()) -> Sent {
        let stream = match crate::peer::connect(&self.env.old.daemon_socket) {
            Ok(stream) => stream,
            Err(error) => return Sent::Nothing(error.to_string()),
        };
        let limit = Some(self.env.answer_limit);
        let mut to = &stream;
        let ready = stream
            .set_write_timeout(limit)
            .and_then(|()| stream.set_read_timeout(limit))
            .and_then(|()| to.write(b"{\"op\":\"shutdown\"}\n"));
        match ready {
            Ok(0) => return Sent::Nothing("nothing was written".into()),
            Err(error) => return Sent::Nothing(error.to_string()),
            Ok(first) => {
                written();
                if to.write_all(&b"{\"op\":\"shutdown\"}\n"[first..]).is_err() {
                    return Sent::Unanswered;
                }
            }
        }
        let mut line = String::new();
        if BufReader::new(&stream)
            .take(1 << 16)
            .read_line(&mut line)
            .is_err()
        {
            return Sent::Unanswered;
        }
        match serde_json::from_str(&line) {
            Ok(DaemonResponse::ShutdownAck) => Sent::Accepted,
            Ok(DaemonResponse::Error { message }) => Sent::Refused(message),
            _ => Sent::Unanswered,
        }
    }

    fn names_of_sessions(&self, state: &State, found: &Found) -> HashMap<SessionId, String> {
        let Some((_, status)) = status_of(found) else {
            return HashMap::new();
        };
        let source = if state.again {
            Some(self.incoming_file())
        } else {
            state.original.as_ref().map(|o| o.set_aside.clone())
        };
        let scratch = self.incoming().join("names.json");
        let names = source
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| self.prepare(&bytes, status, state.again, &scratch).ok())
            .map(|checked| checked.names)
            .unwrap_or_default();
        let _ = fs::remove_file(scratch);
        names
    }

    fn alive(&self, entry: &Entry, table: Option<&[old_install::Process]>) -> bool {
        table.is_none_or(|all| {
            all.iter().any(|p| {
                p.pid == entry.pid && (entry.started_us == 0 || p.started_us == entry.started_us)
            })
        })
    }

    /// Waits until no process of the list lives, at most `limit`.
    fn gone_within(&self, list: &[Entry], limit: Duration) -> bool {
        let mut waited = Duration::ZERO;
        loop {
            let table = self.env.machine.list();
            if !list.iter().any(|e| self.alive(e, table.as_deref())) {
                return true;
            }
            if waited >= limit {
                return false;
            }
            self.env.clock.sleep(POLL);
            waited += POLL;
        }
    }

    /// `SIGKILL` for what is left, each one looked at again before it.
    fn end_left(&self, state: &State) {
        let daemons_last = [false, true].into_iter().flat_map(|daemon| {
            state
                .processes
                .iter()
                .filter(move |e| (e.kind == Kind::Daemon) == daemon)
        });
        for entry in daemons_last {
            let Some(table) = self.env.machine.list() else {
                return;
            };
            let hangard_gone = state.hangard.is_some_and(|id| {
                !table
                    .iter()
                    .any(|p| p.pid == id.pid && p.started_us == id.started_us)
            });
            let same = table.iter().any(|p| {
                p.pid == entry.pid && p.started_us == entry.started_us && p.uid == self.env.old.uid
            });
            if !entry.wait_only
                && entry.started_us != 0
                && same
                && (state.stop_accepted || hangard_gone)
            {
                // Whether it worked is seen in the table.
                let _ = self.env.signals.kill(entry.pid);
            }
        }
    }

    fn stop_wait(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if let Err(error) = self.enter(state, Step::StopWait, progress)? {
            return Ok(failed_after(error));
        }
        if !self.gone_within(&state.processes, STOP_WAIT) {
            self.end_left(state);
            if !self.gone_within(&state.processes, KILL_WAIT) {
                return Ok(Screen::StillStopping);
            }
        }
        // The tabs of the second round are in the file from the moment that
        // their hangard is gone, not before: it may still be stopping.
        if state.again {
            if let Err(error) = self.take_next(state) {
                return Ok(failed_after(error));
            }
        }
        // Rounded up: what was written in the same millisecond is not later.
        state.ended_ms = Some(self.millis() + 1);
        if let Err(error) = self.save(state) {
            return Ok(failed_after(error));
        }
        self.point(Step::StopWait, Edge::After)?;
        self.stop_rush(state, progress)
    }

    fn stop_rush(&mut self, state: &mut State, progress: &mut Listener) -> Flow {
        if let Err(error) = self.enter(state, Step::StopRush, progress)? {
            return Ok(failed_after(error));
        }
        // The result is saved before anything else: a second stop of a daemon
        // that is gone cannot see which folder it used.
        if !state.rush_done {
            // In a second round this result replaces the first one; the folder
            // of the first stays when the second names none.
            let old = (self.env.stop_rush)();
            state.rush_left = match &old.stopped {
                Stopped::Stopped => None,
                Stopped::LeftRunning(reason) => Some(reason.clone()),
            };
            state.rush_source = old
                .source()
                .map(Path::to_owned)
                .or_else(|| state.rush_source.take());
            state.rush_done = true;
            if let Err(error) = self.save(state) {
                return Ok(failed_after(error));
            }
        }
        self.point(Step::StopRush, Edge::After)?;
        self.commit(state, false, progress)
    }

    /// Step 11. `again` is "Try again", or a new start.
    fn commit(&mut self, state: &mut State, again: bool, progress: &mut Listener) -> Flow {
        if let Err(error) = self.enter(state, Step::Commit, progress)? {
            return Ok(failed_after(error));
        }
        match (self.incoming_file().exists(), self.file().exists()) {
            (false, true) => {
                state.step = Step::Done;
                state.after = Some(After::Service);
                if let Err(error) = self.save(state) {
                    return Ok(failed_after(error));
                }
                return Ok(Screen::Moved(state.report()));
            }
            (true, true) => return Ok(Screen::OwnFileAppeared),
            (false, false) => return Ok(failed_after("the new file is missing")),
            (true, false) => {}
        }
        let found = self.find();
        if found.processes.is_none() {
            return Ok(failed_after("cannot list the processes"));
        }
        let window = found.window_may_run();
        if window || daemon_lives(&found) {
            let status = status_of(&found);
            let count = status.map_or(0, |(_, status)| live(status).count());
            let opened = Screen::HangarOpened { tabs: count };
            let Some((pid, status)) = status.filter(|_| again && !window) else {
                return Ok(opened);
            };
            if count > 0 {
                return self.check_again(state, pid, &status.clone(), false, progress);
            }
            // It has no tab: nothing is lost when it stops. A tab that came
            // meanwhile is looked for once more, directly before.
            self.point(Step::Commit, Edge::Noted)?;
            let now = self.find();
            if now.processes.is_none() || now.window_may_run() {
                return Ok(opened);
            }
            match status_of(&now) {
                Some((same, status)) if same == pid => {
                    if live(status).count() > 0 {
                        return self.check_again(state, pid, &status.clone(), false, progress);
                    }
                }
                _ if daemon_lives(&now) => return Ok(opened),
                _ => {}
            }
            let gone = matches!(self.shutdown(&mut || {}), Sent::Accepted | Sent::Unanswered)
                && self.hangard_gone(pid);
            if !gone {
                return Ok(opened);
            }
        }
        // A file at the old place with something that `incoming/` lacks.
        if let Some(screen) = self.merge_old_place(state)? {
            return Ok(screen);
        }
        let sum = sha_file(&self.incoming_file());
        if sum != state.incoming_sha256 && sum != state.next_sha256 {
            return Ok(failed_after("the new file is not the one that was checked"));
        }
        if let Err(error) = self.copy_profiles(state, false) {
            return Ok(failed_after(error));
        }
        if let Err(error) = self.save(state) {
            return Ok(failed_after(error));
        }
        // The copy can take long: a Hangar may have been opened meanwhile.
        self.point(Step::Commit, Edge::Noted)?;
        let found = self.find();
        if found.processes.is_none() || found.window_may_run() || daemon_lives(&found) {
            let count = status_of(&found).map_or(0, |(_, status)| live(status).count());
            return Ok(Screen::HangarOpened { tabs: count });
        }
        match self.rename(&self.incoming_file(), &self.file()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(Screen::OwnFileAppeared)
            }
            Err(error) => return Ok(failed_after(error)),
        }
        if let Err(error) = self.sync(&self.env.data) {
            return Ok(failed_after(error));
        }
        self.point(Step::Commit, Edge::After)?;
        state.step = Step::Done;
        state.after = Some(After::Service);
        if let Err(error) = self.save(state) {
            return Ok(failed_after(error));
        }
        Ok(Screen::Moved(state.report()))
    }

    /// The old place holds a file that adds something to `incoming/`: the
    /// merged file takes its place and the commit goes on. Nothing runs at this
    /// point, so nothing is stopped and there is nothing to confirm.
    fn merge_old_place(&mut self, state: &mut State) -> Result<Option<Screen>, Halt> {
        let Ok(bytes) = fs::read(self.incoming_file()) else {
            return Ok(None);
        };
        let merged = match self.merged_with_old_place(&bytes) {
            Added::Merged(merged) => merged,
            Added::Nothing => return Ok(None),
            Added::NotValid => {
                // It stays where it is, and the report names it.
                state.unmerged = Some(self.env.old.file.clone());
                return Ok(None);
            }
        };
        let written =
            (self.env.fault)().and_then(|()| crate::store::write(&self.next_file(), &merged));
        if let Err(error) = written {
            return Ok(Some(failed_after(error)));
        }
        state.next_sha256 = sha_file(&self.next_file());
        if let Err(error) = self.save(state).and_then(|()| self.take_next(state)) {
            return Ok(Some(failed_after(error)));
        }
        Ok(None)
    }

    fn hangard_gone(&self, pid: u32) -> bool {
        let mut waited = Duration::ZERO;
        while self.started(pid).is_some() {
            if waited >= STOP_WAIT {
                return false;
            }
            self.env.clock.sleep(POLL);
            waited += POLL;
        }
        true
    }

    // ----- the way back --------------------------------------------------

    /// Gives the old file its name back. `Some` is why it did not.
    fn restore(&mut self, state: &mut State) -> Result<Option<Screen>, Halt> {
        let found = self.find();
        // A window cannot be ruled out without the table: the file stays aside.
        if found.processes.is_none() {
            return Ok(Some(failed_before("cannot list the processes")));
        }
        if found.window_may_run() {
            return Ok(Some(window_is_open(&found)));
        }
        state.format = 1;
        state.step = Step::Restore;
        // A full or locked data folder must not keep the old file away.
        let _ = self.save(state);
        self.point(Step::Restore, Edge::Before)?;
        if let Some(original) = state.original.clone() {
            let kept = match self.put_back(&original) {
                Ok(kept) => kept,
                Err(error) => return Ok(Some(failed_after(error))),
            };
            if kept != state.unmerged {
                state.unmerged = kept;
                let _ = self.save(state);
            }
        }
        self.point(Step::Restore, Edge::After)?;
        // The file is back; only the note that nothing was moved is missing.
        if let Err(error) = self.reset() {
            return Ok(Some(not_moved(error, state)));
        }
        Ok(None)
    }

    /// The old file is to come back, and a file may stand in its place now: one
    /// that 0.6.2 wrote in the meantime. What it has more is added to the old
    /// file, nothing is taken away, and both originals keep a name.
    /// Returns the name of a file that could not be merged.
    fn put_back(&self, original: &Original) -> io::Result<Option<PathBuf>> {
        let file = &self.env.old.file;
        if read_checked(file, &original.sha256).is_some() {
            return Ok(None);
        }
        let folder = file.parent().unwrap_or(Path::new("."));
        let aside = read_checked(&original.set_aside, &original.sha256);
        let mut merged = None;
        let mut not_valid = false;
        if let Some(theirs) = fs::read(file).ok().and_then(|bytes| parse(&bytes)) {
            // The restore was done before: the file is the one that Hangar uses.
            if aside.is_none() && !original.set_aside.exists() {
                return Ok(None);
            }
            let base = aside
                .clone()
                .or_else(|| read_checked(&original.copy, &original.sha256))
                .and_then(|bytes| parse(&bytes))
                .ok_or_else(|| io::Error::other("the copy of the old file is lost"))?;
            let mut both = base.clone();
            merge(&mut both, &theirs, true);
            if both == theirs {
                // It is newer and has everything: it stays.
                return Ok(None);
            }
            // A merge that is not valid is not used: the base comes back as it
            // is and the other file keeps a name of its own.
            if both != base {
                if base.valid() && !both.valid() {
                    not_valid = true;
                } else {
                    merged = Some(both);
                }
            }
        }
        let mut kept = None;
        if fs::symlink_metadata(file).is_ok() {
            let name = format!("{FILE}.{}-{}", self.env.old_cli(), self.millis() / 1000);
            let name = free_name(&folder.join(name));
            self.rename(file, &name)?;
            kept = not_valid.then_some(name);
        }
        if let Some(merged) = merged {
            let part = free_name(&folder.join(format!("{FILE}.restoring")));
            (self.env.fault)()?;
            let bytes = serde_json::to_vec_pretty(&for_the_old_app(&merged))?;
            write_new(&part, &bytes)?;
            self.rename(&part, file)?;
        } else if aside.is_some() {
            self.rename(&original.set_aside, file)?;
        } else {
            let bytes = read_checked(&original.copy, &original.sha256)
                .ok_or_else(|| io::Error::other("the copy of the old file is lost"))?;
            let part = free_name(&folder.join(format!("{FILE}.restoring")));
            (self.env.fault)()?;
            write_new(&part, &bytes)?;
            self.rename(&part, file)?;
        }
        self.sync(folder)?;
        Ok(kept)
    }

    // ----- profiles ------------------------------------------------------

    /// Step 7, and the second copy of step 11: the `claude` folders of the
    /// profiles that the new file names.
    fn copy_profiles(&self, state: &mut State, first: bool) -> Result<(), String> {
        let text = |e: io::Error| format!("a file could not be read or written: {e}");
        let bytes = fs::read(self.incoming_file()).map_err(text)?;
        let saved: Saved = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let ids = std::iter::once(&saved.active)
            .chain(&saved.inactive)
            .map(|desk| desk.profile.id.clone())
            .filter(|id| id != crate::profiles::DEFAULT);
        let (mut plan, mut total, mut appended) = (Vec::new(), 0u64, 0u64);
        for id in ids {
            let folder = |cli: &str| self.env.home.join(format!(".{cli}/profiles/{id}/claude"));
            let (from, to) = (folder(OLD.cli), folder(NEW.cli));
            if !from.is_dir() {
                continue;
            }
            state.sign_in_again = true;
            private_folder(&to).map_err(text)?;
            plan_copy(&from, &to, &state.copied, &mut plan, &mut appended).map_err(text)?;
        }
        for one in &plan {
            total += one.size;
        }
        // A clone needs almost no space on one volume. Room is kept for a
        // second copy of what can still change.
        let needed = if !first {
            total
        } else if self.env.disk.same_volume(&self.env.home, &self.env.data) {
            appended
        } else {
            total + appended
        };
        let free = self
            .env
            .disk
            .free(&self.env.home)
            .ok_or("cannot read the free space")?;
        if free < needed {
            return Err("there is not enough free space".into());
        }
        for one in plan {
            (self.env.fault)().map_err(text)?;
            one.run(&mut state.copied).map_err(text)?;
        }
        Ok(())
    }

    // ----- conversations -------------------------------------------------

    fn places(&self) -> Places {
        Places {
            sessions: Some(self.env.home.join(".claude/sessions")),
            home: Some(self.env.home.clone()),
            processes: Arc::new(Asked(Arc::clone(&self.env.machine))),
        }
    }

    /// The names of the tabs whose conversation a background job has. The tabs
    /// themselves still hold theirs.
    fn in_background(&self, saved: &Saved) -> Vec<String> {
        let places = self.places();
        let mut names = Vec::new();
        for desk in std::iter::once(&saved.active).chain(&saved.inactive) {
            let mut guard = Guard::of(&places, &desk.profile.id);
            for tab in desk.workspaces.iter().flat_map(|w| &w.tabs) {
                if ids_in(tab).any(|id| guard.runs_in_background(id)) {
                    names.push(tab_name(tab));
                }
            }
        }
        names
    }

    /// What the guard says about each saved id of the file `bytes`.
    fn ask(&self, bytes: &[u8], gone: Option<SystemTime>) -> Vec<Conversation> {
        let Ok(saved) = serde_json::from_slice::<Saved>(bytes) else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for desk in std::iter::once(&saved.active).chain(&saved.inactive) {
            for tab in desk.workspaces.iter().flat_map(|w| &w.tabs) {
                let id = tab
                    .claude_session_id
                    .as_ref()
                    .or(tab.waiting_claude_session_id.as_ref());
                if let Some(id) = id {
                    all.push(Conversation {
                        tab_id: tab.tab_id.clone(),
                        name: tab_name(tab),
                        profile: desk.profile.id.clone(),
                        id: id.clone(),
                        answer: Resume::Unknown,
                    });
                }
            }
        }
        let places = self.places();
        let guard = |profile: &str| {
            let guard = Guard::of(&places, profile);
            match gone {
                Some(at) => guard.holders_gone(at),
                None => guard,
            }
        };
        // One round for all tabs; an unknown one is asked again, together.
        let mut written = Vec::new();
        for round in 0..=AGAIN_TIMES {
            let mut guards: HashMap<String, Guard> = HashMap::new();
            for (at, one) in all.iter_mut().enumerate() {
                if one.answer != Resume::Unknown {
                    continue;
                }
                let guard = guards
                    .entry(one.profile.clone())
                    .or_insert_with(|| guard(&one.profile));
                one.answer = match guard.ask(&one.id) {
                    Answer::Held => Resume::Held,
                    Answer::Unknown => Resume::Unknown,
                    Answer::Free(free) => {
                        let end = free.end.clone();
                        if free.written.is_some() {
                            written.push((at, free));
                        }
                        Resume::Free { end }
                    }
                };
            }
            if round == AGAIN_TIMES || all.iter().all(|c| c.answer != Resume::Unknown) {
                break;
            }
            self.env.clock.sleep(AGAIN);
        }
        // A free one that was written lately is watched once, for all.
        if !written.is_empty() {
            self.env.clock.sleep(WATCH);
            let mut guards: HashMap<String, Guard> = HashMap::new();
            for (at, before) in written {
                let one = &mut all[at];
                let guard = guards
                    .entry(one.profile.clone())
                    .or_insert_with(|| guard(&one.profile));
                one.answer = match guard.confirm(&one.id, &before) {
                    Answer::Free(free) => Resume::Free { end: free.end },
                    Answer::Held => Resume::Held,
                    Answer::Unknown => Resume::Unknown,
                };
            }
        }
        all
    }
}

impl Env {
    /// The command of the old installation, without the channel.
    fn old_cli(&self) -> &str {
        self.old.program.trim_end_matches("-preview")
    }
}

/// The process table of the move, as the guard asks for it.
struct Asked(Arc<dyn Machine>);

impl claude_session::Processes for Asked {
    fn table(&self) -> Vec<(u32, u32)> {
        let all = self.0.list().unwrap_or_default();
        all.iter().map(|p| (p.pid, p.ppid)).collect()
    }
    fn args(&self, pid: u32) -> Vec<String> {
        self.0.args(pid).unwrap_or_default()
    }
    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        self.0.cwd(pid)
    }
    fn start(&self, pid: u32) -> Option<i64> {
        i64::try_from(self.0.start(pid)? / 1_000_000).ok()
    }
}

fn window_is_open(found: &Found) -> Screen {
    let status = status_of(found).map(|(_, status)| status);
    let tabs = status.map_or(0, |status| live(status).count());
    // A window that could not be read counts too.
    let runs = status.is_none()
        && found
            .processes
            .iter()
            .flatten()
            .any(|p| p.role == Role::Window);
    Screen::Found {
        tabs,
        window: if runs {
            Window::OpenRunsTabs
        } else {
            Window::Open
        },
    }
}

/// The tabs with a conversation, also one that waits, and those without.
fn counts(saved: &Saved) -> (usize, usize) {
    let (with, without): (Vec<_>, Vec<_>) =
        tabs(saved).partition(|(_, tab)| ids_in(tab).count() > 0);
    (with.len(), without.len())
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn save_move_ids(
    status: &DaemonStatus,
    file: &Path,
    at: &dyn Fn(&[&serde_json::Value]) -> HashMap<SessionId, (usize, usize, usize)>,
    sessions_dir: &dyn Fn(&crate::profiles::Binding) -> Option<PathBuf>,
    table: Arc<dyn Fn() -> Vec<(u32, u32)> + Send + Sync>,
    args: &dyn Fn(u32) -> Vec<String>,
    starts: crate::claude_session::Starts,
) -> Result<Vec<String>, String> {
    crate::claude_scan::save_ids_at_keeping_names(
        status,
        file,
        at,
        sessions_dir,
        table,
        args,
        starts,
    )
}

fn folder_name(folder: &Path) -> String {
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn tab_name(tab: &SavedTab) -> String {
    let folder = || tab.folder.as_deref().map(folder_name);
    tab.session_name.clone().or_else(folder).unwrap_or_default()
}

/// The conversations of a file, as the tabs name them.
fn ids_of(bytes: &[u8]) -> Vec<Conversation> {
    let Some(saved) = parse(bytes) else {
        return Vec::new();
    };
    let desks = std::iter::once(&saved.active).chain(&saved.inactive);
    desks
        .flat_map(|desk| {
            desk.workspaces.iter().flat_map(move |w| {
                w.tabs.iter().flat_map(move |tab| {
                    ids_in(tab).map(move |id| Conversation {
                        tab_id: tab.tab_id.clone(),
                        name: tab_name(tab),
                        profile: desk.profile.id.clone(),
                        id: id.clone(),
                        answer: Resume::Unknown,
                    })
                })
            })
        })
        .collect()
}

fn parse(bytes: &[u8]) -> Option<Saved> {
    serde_json::from_slice(bytes).ok()
}

/// The tab of an id that has no place in its tab: the same folder and name,
/// with the id waiting.
fn displaced_tab(proto: &SavedTab, id: &str) -> SavedTab {
    let mut tab = proto.clone();
    tab.tab_id = None;
    tab.pinned = false;
    tab.resume_pending = false;
    tab.claude_session_id = None;
    tab.waiting_claude_session_id = Some(id.to_owned());
    tab.further_waiting_session_ids = Vec::new();
    tab.other_agent = None;
    tab
}

/// An id that has no place in its tab: a tab of its own, with the same folder,
/// at the end of the same workspace.
fn push_displaced(saved: &mut Saved, at: TabRef, id: &str, proto: SavedTab) {
    let tab = displaced_tab(&proto, id);
    let desk = match at.desk {
        0 => &mut saved.active,
        n => &mut saved.inactive[n - 1],
    };
    desk.workspaces[at.workspace].tabs.push(tab);
}

/// The file as Hangar 0.6.2 reads it: version 1 and the fields of its `Saved`,
/// and no others. Its `load` leaves a file of a higher version alone. A
/// conversation that waits is written as the conversation of its tab, as 0.6.2
/// had it. Inactive desks, the profile, `auth_source` and the waiting id stay in
/// the file of Rusterm and in the original files.
fn for_the_old_app(saved: &Saved) -> Value {
    fn keep(value: &mut Value, allowed: &[&str]) {
        if let Some(object) = value.as_object_mut() {
            object.retain(|key, _| allowed.contains(&key.as_str()));
        }
    }
    let desk = saved.default_desk();
    let mut document = serde_json::json!({
        "version": 1,
        "selected": desk.selected,
        "workspaces": serde_json::to_value(&desk.workspaces).unwrap_or_default(),
    });
    if let Some(size) = saved.font_size {
        document["font_size"] = size.into();
    }
    if let Ok(sort) = serde_json::to_value(desk.workspace_sort) {
        if desk.workspace_sort != crate::sort::SortOrder::default() {
            document["workspace_sort"] = sort;
        }
    }
    if !saved.features.is_default() {
        document["features"] = serde_json::to_value(saved.features).unwrap_or_default();
    }
    if saved.inspector_open {
        document["inspector_open"] = true.into();
    }
    for space in document["workspaces"].as_array_mut().into_iter().flatten() {
        keep(
            space,
            &[
                "name", "folder", "selected", "pinned", "tab_sort", "features", "tabs",
            ],
        );
        for tab in space["tabs"].as_array_mut().into_iter().flatten() {
            if tab["claude_session_id"].is_null() {
                if let Some(waiting) = tab["waiting_claude_session_id"].as_str() {
                    tab["claude_session_id"] = waiting.into();
                }
            }
            keep(
                tab,
                &[
                    "tab_id",
                    "folder",
                    "pinned",
                    "claude_session_id",
                    "session_name",
                    "former_name",
                    "last_status",
                    "task_summary",
                    "features",
                ],
            );
        }
    }
    document
}

fn blank_like(proto: &SavedTab) -> SavedTab {
    let mut tab = proto.clone();
    tab.tab_id = None;
    tab.pinned = false;
    tab.resume_pending = false;
    tab.claude_session_id = None;
    tab.waiting_claude_session_id = None;
    tab.further_waiting_session_ids = Vec::new();
    tab.other_agent = None;
    tab.session_name = None;
    tab.former_name = None;
    tab.named_here = false;
    tab.claude_name = None;
    tab.last_status = None;
    tab.task_summary = None;
    tab.features = crate::store::FeatureOverrides::default();
    tab
}

fn ids_in(tab: &SavedTab) -> impl Iterator<Item = &String> {
    [&tab.claude_session_id, &tab.waiting_claude_session_id]
        .into_iter()
        .flatten()
        .chain(&tab.further_waiting_session_ids)
}

fn says_something(tab: &SavedTab) -> bool {
    tab.pinned || tab.session_name.is_some() || ids_in(tab).next().is_some()
}

/// A tab with its place in the other file, which the order may follow.
struct Slot {
    tab: SavedTab,
    rank: Option<(String, usize)>,
}

/// Adds to `base` what `other` has and `base` lacks, and takes nothing away:
/// tabs, conversation ids, pins, names, settings, workspaces with their name,
/// pin and folder, and the tabs that moved into them. Tabs are matched by
/// conversation id, then `tab_id`, then place. `other_newer` says that its
/// names and its order win.
fn merge(base: &mut Saved, other: &Saved, other_newer: bool) {
    for theirs in std::iter::once(&other.active).chain(&other.inactive) {
        let id = &theirs.profile.id;
        if base.active.profile.id == *id {
            merge_desk(&mut base.active, theirs, other_newer);
        } else if let Some(mine) = base.inactive.iter_mut().find(|d| d.profile.id == *id) {
            merge_desk(mine, theirs, other_newer);
        } else {
            base.inactive.push(theirs.clone());
        }
    }
}

fn merge_desk(mine: &mut SavedDesk, theirs: &SavedDesk, newer: bool) {
    let mut created: HashSet<String> = HashSet::new();
    for space in &theirs.workspaces {
        if !mine.workspaces.iter().any(|w| w.name == space.name) {
            let mut made = space.clone();
            made.tabs.clear();
            mine.workspaces.push(made);
            created.insert(space.name.clone());
        }
    }
    let had: Vec<bool> = mine.workspaces.iter().map(|w| !w.tabs.is_empty()).collect();
    let names: Vec<String> = mine.workspaces.iter().map(|w| w.name.clone()).collect();
    let index_of = |name: &str| names.iter().position(|n| n == name);
    let mut slots: Vec<Vec<Slot>> = mine
        .workspaces
        .iter_mut()
        .map(|w| {
            std::mem::take(&mut w.tabs)
                .into_iter()
                .map(|tab| Slot { tab, rank: None })
                .collect()
        })
        .collect();
    let proto = slots
        .iter()
        .flatten()
        .map(|slot| slot.tab.clone())
        .chain(
            theirs
                .workspaces
                .iter()
                .flat_map(|w| w.tabs.iter().cloned()),
        )
        .next();

    // Match: by conversation id, then by `tab_id`, then by place.
    let others: Vec<(usize, usize, &SavedTab)> = theirs
        .workspaces
        .iter()
        .enumerate()
        .flat_map(|(w, space)| {
            space
                .tabs
                .iter()
                .enumerate()
                .map(move |(t, tab)| (w, t, tab))
        })
        .collect();
    let mut taken: HashSet<(usize, usize)> = HashSet::new();
    let mut matched: Vec<Option<(usize, usize)>> = vec![None; others.len()];
    let all_slots = |slots: &Vec<Vec<Slot>>| -> Vec<(usize, usize)> {
        slots
            .iter()
            .enumerate()
            .flat_map(|(w, list)| (0..list.len()).map(move |t| (w, t)))
            .collect()
    };
    let positions = all_slots(&slots);
    for (n, (_, _, tab)) in others.iter().enumerate() {
        matched[n] = positions.iter().copied().find(|at| {
            !taken.contains(at)
                && ids_in(tab).any(|id| ids_in(&slots[at.0][at.1].tab).any(|mine| mine == id))
        });
        if let Some(at) = matched[n] {
            taken.insert(at);
        }
    }
    for (n, (_, _, tab)) in others.iter().enumerate() {
        if matched[n].is_some() {
            continue;
        }
        matched[n] = positions.iter().copied().find(|at| {
            !taken.contains(at)
                && tab.tab_id.is_some()
                && slots[at.0][at.1].tab.tab_id == tab.tab_id
        });
        if let Some(at) = matched[n] {
            taken.insert(at);
        }
    }
    for (n, (w, t, tab)) in others.iter().enumerate() {
        if matched[n].is_some() {
            continue;
        }
        let Some(mine_w) = index_of(&theirs.workspaces[*w].name) else {
            continue;
        };
        let at = (mine_w, *t);
        let free = !taken.contains(&at) && slots[mine_w].get(*t).is_some();
        matched[n] = free
            .then(|| &slots[mine_w][*t].tab)
            .filter(|mine| {
                mine.folder == tab.folder
                    && ids_in(tab).next().is_none()
                    && ids_in(mine).next().is_none()
            })
            .map(|_| at);
        if let Some(at) = matched[n] {
            taken.insert(at);
        }
    }

    // Merge what the matched tabs say, and note where they go.
    let mut displaced: Vec<(usize, String, SavedTab)> = Vec::new();
    let mut moves: Vec<((usize, usize), String)> = Vec::new();
    for (n, (w, t, tab)) in others.iter().enumerate() {
        let Some(at) = matched[n] else { continue };
        let name = theirs.workspaces[*w].name.clone();
        let slot = &mut slots[at.0][at.1];
        for gone in merge_tab(&mut slot.tab, tab, newer) {
            displaced.push((at.0, gone, slot.tab.clone()));
        }
        slot.rank = Some((name.clone(), *t));
        if names[at.0] != name {
            moves.push((at, name));
        }
    }
    // Moves, from the back so that places stay valid.
    moves.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut moved: Vec<(usize, Slot)> = Vec::new();
    for ((w, t), name) in moves {
        let slot = slots[w].remove(t);
        if let Some(to) = index_of(&name) {
            moved.push((to, slot));
        }
    }
    moved.sort_by_key(|(_, slot)| slot.rank.as_ref().map(|(_, t)| *t));
    for (to, slot) in moved {
        slots[to].push(slot);
    }
    // Tabs that only the other file has.
    let known: HashSet<String> = slots
        .iter()
        .flatten()
        .flat_map(|slot| ids_in(&slot.tab).cloned())
        .collect();
    for (n, (w, t, tab)) in others.iter().enumerate() {
        if matched[n].is_some() {
            continue;
        }
        let name = &theirs.workspaces[*w].name;
        let Some(to) = index_of(name) else { continue };
        let ids: Vec<&String> = ids_in(tab).collect();
        // Every id sits in a tab already: the pin and the name go to that tab
        // when it lacks them, and a name that it cannot take gets a tab.
        if says_something(tab) && !ids.is_empty() && ids.iter().all(|id| known.contains(*id)) {
            let host = slots
                .iter()
                .flatten()
                .position(|slot| ids_in(&slot.tab).any(|have| ids.contains(&have)));
            if let Some(host) = host {
                let slot = slots.iter_mut().flatten().nth(host).expect("a host");
                slot.tab.pinned |= tab.pinned;
                match (&slot.tab.session_name, &tab.session_name) {
                    (None, Some(_)) => take_name(&mut slot.tab, tab),
                    (Some(have), Some(name)) if have != name => {
                        slots[to].push(Slot {
                            tab: displaced_tab(tab, ids[0]),
                            rank: None,
                        });
                    }
                    _ => {}
                }
            }
            continue;
        }
        let wanted = if says_something(tab) {
            ids.is_empty() || ids.iter().any(|id| !known.contains(*id))
        } else {
            created.contains(name)
        };
        if wanted {
            slots[to].push(Slot {
                tab: (*tab).clone(),
                rank: Some((name.clone(), *t)),
            });
        }
    }
    // A workspace that lost its last tab to a move keeps a blank one.
    for (w, list) in slots.iter_mut().enumerate() {
        if list.is_empty() && (had[w] || created.contains(&names[w])) {
            if let Some(proto) = &proto {
                list.push(Slot {
                    tab: blank_like(proto),
                    rank: None,
                });
            }
        }
    }
    // Workspaces: pin, folder and settings.
    for space in &theirs.workspaces {
        let Some(w) = index_of(&space.name) else {
            continue;
        };
        let mine_space = &mut mine.workspaces[w];
        mine_space.pinned |= space.pinned;
        if mine_space.folder.is_none() {
            mine_space.folder.clone_from(&space.folder);
        }
        if mine_space.features.is_default() {
            mine_space.features = space.features;
        }
    }
    // When both have the same tabs, the order of the newer file.
    for (w, list) in slots.iter_mut().enumerate() {
        let same = !list.is_empty()
            && list.iter().all(|slot| {
                slot.rank
                    .as_ref()
                    .is_some_and(|(name, _)| *name == names[w])
            });
        if newer && same {
            list.sort_by_key(|slot| slot.rank.as_ref().map(|(_, t)| *t));
            if let Some(space) = theirs.workspaces.iter().find(|t| t.name == names[w]) {
                mine.workspaces[w].selected = space.selected;
            }
        }
    }
    for (w, id, proto) in displaced {
        slots[w].push(Slot {
            tab: displaced_tab(&proto, &id),
            rank: None,
        });
    }
    for (w, list) in slots.into_iter().enumerate() {
        let space = &mut mine.workspaces[w];
        space.tabs = list.into_iter().map(|slot| slot.tab).collect();
        space.selected = space.selected.min(space.tabs.len().saturating_sub(1));
    }
    // The same workspaces: the order of the newer file. The selection follows
    // its workspace.
    let same = mine
        .workspaces
        .iter()
        .all(|w| theirs.workspaces.iter().any(|t| t.name == w.name))
        && mine.workspaces.len() == theirs.workspaces.len();
    if newer && same {
        let position = |name: &str| theirs.workspaces.iter().position(|t| t.name == name);
        mine.workspaces.sort_by_key(|w| position(&w.name));
        mine.selected = theirs.selected;
    }
}

/// The name of `from`, with what says where it came from.
fn take_name(to: &mut SavedTab, from: &SavedTab) {
    to.session_name.clone_from(&from.session_name);
    to.named_here = from.named_here;
    to.claude_name.clone_from(&from.claude_name);
}

/// What a tab of the other file adds to the matched tab. The result is the
/// ids that the tab had and no longer holds: each gets a tab of its own.
fn merge_tab(mine: &mut SavedTab, theirs: &SavedTab, newer: bool) -> Vec<String> {
    mine.pinned |= theirs.pinned;
    match (&mine.session_name, &theirs.session_name) {
        (None, Some(_)) => take_name(mine, theirs),
        (Some(_), Some(_)) if newer => take_name(mine, theirs),
        _ => {}
    }
    if mine.former_name.is_none() {
        mine.former_name.clone_from(&theirs.former_name);
    }
    if mine.last_status.is_none() {
        mine.last_status.clone_from(&theirs.last_status);
    }
    if mine.task_summary.is_none() {
        mine.task_summary.clone_from(&theirs.task_summary);
    }
    if mine.features.is_default() {
        mine.features = theirs.features;
    }
    for (id, level) in &theirs.claude_efforts {
        if newer || !mine.claude_efforts.contains_key(id) {
            mine.claude_efforts.insert(id.clone(), level.clone());
        }
    }
    if mine.auth_source.native() && !theirs.auth_source.native() {
        mine.auth_source = theirs.auth_source;
    }
    if theirs.other_agent.is_some() && (newer || mine.other_agent.is_none()) {
        mine.other_agent.clone_from(&theirs.other_agent);
    }
    let lacks = ids_in(theirs).any(|id| !ids_in(mine).any(|have| have == id));
    if !lacks {
        return Vec::new();
    }
    let first = theirs
        .claude_session_id
        .clone()
        .or(theirs.waiting_claude_session_id.clone());
    let second = theirs
        .waiting_claude_session_id
        .clone()
        .or(theirs.claude_session_id.clone());
    let mut gone: Vec<String> = ids_in(mine)
        .filter(|id| Some(*id) != first.as_ref() && Some(*id) != second.as_ref())
        .filter(|id| !theirs.further_waiting_session_ids.contains(id))
        .cloned()
        .collect();
    gone.dedup();
    mine.claude_session_id = first;
    mine.waiting_claude_session_id = second;
    mine.further_waiting_session_ids
        .clone_from(&theirs.further_waiting_session_ids);
    gone
}

/// Every tab, numbered as `old_install` numbers them.
fn tabs(saved: &Saved) -> impl Iterator<Item = (TabRef, &SavedTab)> {
    let desks = std::iter::once(&saved.active).chain(&saved.inactive);
    desks.enumerate().flat_map(|(desk, value)| {
        value
            .workspaces
            .iter()
            .enumerate()
            .flat_map(move |(workspace, value)| {
                value.tabs.iter().enumerate().map(move |(tab, value)| {
                    let at = TabRef {
                        desk,
                        workspace,
                        tab,
                    };
                    (at, value)
                })
            })
    })
}

fn tabs_mut(saved: &mut Saved) -> impl Iterator<Item = (TabRef, &mut SavedTab)> {
    let desks = std::iter::once(&mut saved.active).chain(&mut saved.inactive);
    desks.enumerate().flat_map(|(desk, value)| {
        value
            .workspaces
            .iter_mut()
            .enumerate()
            .flat_map(move |(workspace, value)| {
                value.tabs.iter_mut().enumerate().map(move |(tab, value)| {
                    let at = TabRef {
                        desk,
                        workspace,
                        tab,
                    };
                    (at, value)
                })
            })
    })
}

/// A new tab at the end of its workspace.
fn add_tab(
    saved: &mut Saved,
    added: &old_install::Added,
    info: Option<&crate::daemon::SessionInfo>,
) -> (usize, usize, usize) {
    let desk = std::iter::once(&saved.active)
        .chain(&saved.inactive)
        .position(|desk| desk.profile.id == added.profile);
    // A session of a profile that the file does not have goes to Default.
    let desk = desk.unwrap_or(match saved.profile_index {
        0 => 0,
        _ => 1,
    });
    let value: &mut SavedDesk = match desk {
        0 => &mut saved.active,
        _ => &mut saved.inactive[desk - 1],
    };
    let workspace = value
        .workspaces
        .iter()
        .position(|w| w.name == added.workspace);
    let workspace = workspace.unwrap_or_else(|| {
        value.workspaces.push(SavedWorkspace {
            worktree_layout: Default::default(),
            name: added.workspace.clone(),
            folder: Some(added.folder.clone()),
            selected: 0,
            pinned: false,
            tab_sort: Default::default(),
            features: Default::default(),
            console_tab_id: None,
            tabs: Vec::new(),
        });
        value.workspaces.len() - 1
    });
    let auth_source = if value.profile.native() {
        Default::default()
    } else {
        info.map_or(value.profile.source, |info| info.binding.auth_source)
    };
    let tabs = &mut value.workspaces[workspace].tabs;
    tabs.push(SavedTab {
        auth_source,
        tab_id: info.and_then(|info| info.tab_id.clone()),
        folder: Some(added.folder.clone()),
        pinned: false,
        claude_session_id: None,
        waiting_claude_session_id: None,
        further_waiting_session_ids: Vec::new(),
        other_agent: None,
        resume_pending: false,
        own_waits: false,
        session_name: None,
        former_name: None,
        named_here: false,
        claude_name: None,
        last_status: None,
        task_summary: None,
        claude_efforts: Default::default(),
        features: Default::default(),
    });
    (desk, workspace, tabs.len() - 1)
}

// ----- files ---------------------------------------------------------------

fn load(data: &Path) -> Loaded {
    let bytes = match fs::read(data.join("move.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
        Err(_) => return Loaded::Broken,
    };
    match serde_json::from_slice::<State>(&bytes) {
        Ok(state) if state.format == 1 => Loaded::State(Box::new(state)),
        _ => Loaded::Broken,
    }
}

/// Whether Rusterm has its file and nothing of a move is left, without the
/// lock: for a start that cannot get it.
pub(crate) fn is_in_use(env: &Env) -> bool {
    env.data.join(FILE).exists()
        && match load(&env.data) {
            Loaded::Missing => true,
            Loaded::Broken => false,
            Loaded::State(state) => {
                matches!(state.step, Step::Idle | Step::Done) && state.after.is_none()
            }
        }
}

fn private_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)
}

fn write_new(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    to.write_all(bytes)?;
    to.sync_all()
}

fn sync_folder(folder: &Path) -> io::Result<()> {
    File::open(folder)?.sync_all()
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

/// A rename that never replaces a file.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both are C strings that live for the call.
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `path`, or the first of `path.2`, `path.3`, … that nothing has.
fn free_name(path: &Path) -> PathBuf {
    let mut found = path.to_owned();
    let mut number = 1;
    while fs::symlink_metadata(&found).is_ok() {
        number += 1;
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{number}"));
        found = name.into();
    }
    found
}

fn sha(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_file(file: &Path) -> Option<String> {
    let mut from = File::open(file).ok()?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        match from.read(&mut buffer).ok()? {
            0 => return Some(hex(&digest.finalize())),
            read => digest.update(&buffer[..read]),
        }
    }
}

/// The bytes of `file` when they are the ones with this checksum.
fn read_checked(file: &Path, sha256: &str) -> Option<Vec<u8>> {
    fs::read(file).ok().filter(|bytes| sha(bytes) == sha256)
}

/// How the file `a` stands to the file `b`.
#[derive(PartialEq)]
enum Against {
    Same,
    /// `a` is how `b` begins.
    Beginning,
    /// `b` is how `a` begins.
    Longer,
    Apart,
}

fn compare(a: &Path, b: &Path) -> io::Result<Against> {
    let (size_a, size_b) = (fs::metadata(a)?.len(), fs::metadata(b)?.len());
    let mut a = File::open(a)?.take(size_a.min(size_b));
    let mut b = File::open(b)?.take(size_a.min(size_b));
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let read = a.read(&mut x)?;
        if read == 0 {
            break;
        }
        b.read_exact(&mut y[..read])?;
        if x[..read] != y[..read] {
            return Ok(Against::Apart);
        }
    }
    Ok(match size_a.cmp(&size_b) {
        std::cmp::Ordering::Equal => Against::Same,
        std::cmp::Ordering::Less => Against::Beginning,
        std::cmp::Ordering::Greater => Against::Longer,
    })
}

/// One file or link of a profile that is to be written.
struct Planned {
    from: PathBuf,
    to: PathBuf,
    size: u64,
    /// What is there gets another name first.
    keep: bool,
    /// Nothing was there.
    new: bool,
}

/// Claude Code only appends to a transcript.
fn appends(file: &Path) -> bool {
    file.extension().is_some_and(|e| e == "jsonl")
}

fn plan_copy(
    from: &Path,
    to: &Path,
    ours: &BTreeMap<String, String>,
    plan: &mut Vec<Planned>,
    appended: &mut u64,
) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        let found = match fs::symlink_metadata(&from) {
            Ok(found) => found,
            // A temporary file that went away between the listing and now.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let there = fs::symlink_metadata(&to).is_ok();
        if found.is_dir() {
            private_folder(&to)?;
            plan_copy(&from, &to, ours, plan, appended)?;
        } else if found.is_symlink() {
            if !there {
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            }
        } else if found.is_file() {
            if appends(&from) {
                *appended += found.len();
            }
            let keep = if !there {
                false
            } else {
                match compare(&to, &from)? {
                    Against::Same => continue,
                    Against::Beginning if appends(&from) => false,
                    // Longer, or gone apart: both stay.
                    _ if appends(&from) => continue,
                    _ => ours.get(to.to_string_lossy().as_ref()) != sha_file(&to).as_ref(),
                }
            };
            plan.push(Planned {
                from,
                to,
                size: found.len(),
                keep,
                new: !there,
            });
        }
    }
    Ok(())
}

impl Planned {
    fn run(self, ours: &mut BTreeMap<String, String>) -> io::Result<()> {
        let mut name = self.to.as_os_str().to_owned();
        name.push(".part");
        let part = free_name(Path::new(&name));
        // A clone on APFS.
        match fs::copy(&self.from, &part) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        File::open(&part)?.sync_all()?;
        let same = compare(&part, &self.from)?;
        // A transcript can grow while it is copied.
        if !(same == Against::Same || appends(&self.from) && same == Against::Beginning) {
            return Err(io::Error::other("the copy is different from the original"));
        }
        if self.keep {
            let mut name = self.to.as_os_str().to_owned();
            name.push(".before-move");
            rename_new(&self.to, &free_name(Path::new(&name)))?;
        }
        if self.new {
            rename_new(&part, &self.to)?;
        } else {
            fs::rename(&part, &self.to)?;
        }
        if !appends(&self.to) {
            let sum = sha_file(&self.to).ok_or_else(|| io::Error::other("cannot read a copy"))?;
            ours.insert(self.to.to_string_lossy().into_owned(), sum);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_session::counted::TABLES;

    #[test]
    fn the_start_of_one_process_of_this_mac_is_asked_without_the_table() {
        let pid = std::process::id();
        let list = Mac.list().unwrap();
        let listed = list.iter().find(|p| p.pid == pid).unwrap().started_us;
        let before = TABLES.with(std::cell::Cell::get);
        assert_eq!(Mac.start(pid), Some(listed));
        // Above every process id of macOS.
        assert_eq!(Mac.start(200_001), None);
        assert_eq!(TABLES.with(std::cell::Cell::get), before);
    }

    #[test]
    fn a_name_moves_in_with_where_it_came_from() {
        let tab = |text: &str| serde_json::from_str::<SavedTab>(text).unwrap();
        let theirs = tab(concat!(
            r#"{"folder":null,"session_name":"mine","named_here":true,"#,
            r#""claude_name":{"conversation":"one","name":"old"}}"#,
        ));
        let mut mine = tab(r#"{"folder":null}"#);
        merge_tab(&mut mine, &theirs, false);
        assert_eq!(mine.session_name.as_deref(), Some("mine"));
        assert!(mine.named_here);
        assert_eq!(mine.claude_name, theirs.claude_name);
        let made = blank_like(&theirs);
        assert!(!made.named_here);
        assert_eq!(made.claude_name, None);
    }

    #[test]
    fn a_tab_made_from_another_has_not_its_agent() {
        let proto: SavedTab = serde_json::from_str(
            r#"{"folder":null,"other_agent":{"kind":"agy","session_id":"a"}}"#,
        )
        .unwrap();
        assert_eq!(displaced_tab(&proto, "x").other_agent, None);
        assert_eq!(blank_like(&proto).other_agent, None);
    }

    #[test]
    fn a_merge_keeps_the_conversation_of_another_agent() {
        let tab = |id: Option<&str>| -> SavedTab {
            let agent = id.map(|id| format!(r#"{{"kind":"agy","session_id":"{id}"}}"#));
            let agent = agent.unwrap_or_else(|| "null".to_owned());
            serde_json::from_str(&format!(r#"{{"folder":null,"other_agent":{agent}}}"#)).unwrap()
        };
        let id = |tab: &SavedTab| tab.other_agent.as_ref().map(|a| a.session_id.clone());
        for (ours, theirs, newer, kept) in [
            (None, Some("b"), false, "b"),
            (Some("a"), Some("b"), false, "a"),
            (Some("a"), Some("b"), true, "b"),
            (Some("a"), None, true, "a"),
        ] {
            let mut mine = tab(ours);
            merge_tab(&mut mine, &tab(theirs), newer);
            assert_eq!(id(&mine).as_deref(), Some(kept), "{ours:?} {theirs:?}");
        }
    }

    #[test]
    fn save_move_ids_keeps_old_app_name_when_new_conversation_has_no_name() {
        let dir = std::env::temp_dir().join(format!("rusterm-move-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::write(
            sessions_dir.join("101.json"),
            r#"{"sessionId":"new-conv","startedAt":200}"#,
        )
        .unwrap();
        let target = dir.join("workspaces.json");
        fs::write(
            &target,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "selected": 0,
                "workspaces": [{
                    "name": "ws",
                    "tabs": [{
                        "folder": "/p",
                        "claude_session_id": "old-conv",
                        "session_name": "named-old"
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let status: DaemonStatus = serde_json::from_value(serde_json::json!({
            "protocol_version": 1,
            "daemon_pid": 1,
            "uptime_secs": 1,
            "sessions": [{
                "id": 1,
                "workspace": "ws",
                "folder": "/p",
                "branch": null,
                "fallback": null,
                "pid": 100,
                "exit": null,
                "status": null,
                "user_input_seq": 0
            }],
            "layout": null
        }))
        .unwrap();
        let places = HashMap::from([(1, (0, 0, 0))]);
        crate::claude_session::set_test_process_names(Some(HashMap::from([(
            100,
            b"zsh".to_vec(),
        )])));
        let res = save_move_ids(
            &status,
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (101, 100)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        crate::claude_session::set_test_process_names(None);
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        let tab = &after["workspaces"][0]["tabs"][0];
        assert_eq!(tab["claude_session_id"], "new-conv");
        assert_eq!(
            tab["session_name"], "named-old",
            "move must keep old app name when new conversation has no name"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_move_ids_takes_conversation_on_unknown_ancestry_and_skips_known_inner() {
        let dir = std::env::temp_dir().join(format!(
            "rusterm-move-unknown-ancestry-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        let make_status = |pid: u32| -> DaemonStatus {
            serde_json::from_value(serde_json::json!({
                "protocol_version": 1,
                "daemon_pid": 1,
                "uptime_secs": 1,
                "sessions": [{
                    "id": 1,
                    "workspace": "ws",
                    "folder": "/p",
                    "branch": null,
                    "fallback": null,
                    "pid": pid,
                    "exit": null,
                    "status": null,
                    "user_input_seq": 0
                }],
                "layout": null
            }))
            .unwrap()
        };
        let write_target = |saved_id: Option<&str>| {
            let target = dir.join("workspaces.json");
            let mut tab = serde_json::json!({ "folder": "/p" });
            if let Some(id) = saved_id {
                tab["claude_session_id"] = serde_json::json!(id);
            }
            fs::write(
                &target,
                serde_json::to_vec(&serde_json::json!({
                    "version": 1,
                    "selected": 0,
                    "workspaces": [{ "name": "ws", "tabs": [tab] }]
                }))
                .unwrap(),
            )
            .unwrap();
            target
        };
        let places = HashMap::from([(1, (0, 0, 0))]);
        struct ResetNames;
        impl Drop for ResetNames {
            fn drop(&mut self) {
                crate::claude_session::set_test_process_names(None);
            }
        }
        let _reset = ResetNames;

        // 1. Unreadable shell name (e.g. process just ended) with an older saved id:
        // move must take the newest conversation instead of silently keeping `old-conv`.
        fs::write(
            sessions_dir.join("101.json"),
            r#"{"sessionId":"newest-conv","startedAt":200}"#,
        )
        .unwrap();
        crate::claude_session::set_test_process_names(Some(HashMap::new()));
        let target = write_target(Some("old-conv"));
        let res = save_move_ids(
            &make_status(100),
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (101, 100)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(
            after["workspaces"][0]["tabs"][0]["claude_session_id"], "newest-conv",
            "move must take found conversation when shell name cannot be read"
        );

        // 2. `claude` ancestor with unreadable/empty args: nothing proves it is inner,
        // so move still takes the found conversation.
        crate::claude_session::set_test_process_names(Some(HashMap::from([
            (100, b"zsh".to_vec()),
            (102, b"claude".to_vec()),
        ])));
        let target = write_target(Some("old-conv"));
        let res = save_move_ids(
            &make_status(100),
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (102, 100), (101, 102)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(
            after["workspaces"][0]["tabs"][0]["claude_session_id"], "newest-conv",
            "move must take found conversation when claude ancestor args cannot be read"
        );

        // 3. Known `agy` ancestor: surely inner, so move must leave it out.
        crate::claude_session::set_test_process_names(Some(HashMap::from([
            (100, b"zsh".to_vec()),
            (102, b"agy".to_vec()),
        ])));
        let target = write_target(Some("old-conv"));
        let res = save_move_ids(
            &make_status(100),
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (102, 100), (101, 102)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(
            after["workspaces"][0]["tabs"][0]["claude_session_id"], "old-conv",
            "move must skip claude that is surely inner under agy"
        );

        // 4. Known `claude attach` ancestor with readable args: surely inner, so leave it out.
        crate::claude_session::set_test_process_names(Some(HashMap::from([
            (100, b"zsh".to_vec()),
            (102, b"claude".to_vec()),
        ])));
        let target = write_target(Some("old-conv"));
        let res = save_move_ids(
            &make_status(100),
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (102, 100), (101, 102)]),
            &|pid| {
                if pid == 102 {
                    vec![
                        "/x/bin/claude".to_owned(),
                        "attach".to_owned(),
                        "aaaa".to_owned(),
                    ]
                } else {
                    Vec::new()
                }
            },
            Arc::new(|_| Some(0)),
        );
        // `102` is recognized as `claude attach aaaa`, so inner `101` is skipped;
        // without a matching job file/transcript for `aaaa`, detection reports `Unsure(None)`
        // (reported in `missing`) and keeps `old-conv` instead of taking `newest-conv`.
        assert_eq!(res, Ok(vec!["p".to_owned()]));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(
            after["workspaces"][0]["tabs"][0]["claude_session_id"], "old-conv",
            "move must skip claude that is surely inner under readable claude attach"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_in_unknown_ancestry_takes_id_but_keeps_name_and_owner() {
        let dir = std::env::temp_dir().join(format!(
            "rusterm-move-point1-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::write(
            sessions_dir.join("102.json"),
            r#"{"sessionId":"conv-b","name":"Other Name","startedAt":200}"#,
        )
        .unwrap();
        let target = dir.join("workspaces.json");
        fs::write(
            &target,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "selected": 0,
                "workspaces": [{
                    "name": "ws",
                    "tabs": [{
                        "folder": "/p",
                        "claude_session_id": "conv-a",
                        "session_name": "named-old"
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let status: DaemonStatus = serde_json::from_value(serde_json::json!({
            "protocol_version": 1,
            "daemon_pid": 1,
            "uptime_secs": 1,
            "sessions": [{
                "id": 1,
                "workspace": "ws",
                "folder": "/p",
                "branch": null,
                "fallback": null,
                "pid": 100,
                "exit": null,
                "status": null,
                "user_input_seq": 0
            }],
            "layout": null
        }))
        .unwrap();
        struct ResetNames;
        impl Drop for ResetNames {
            fn drop(&mut self) {
                crate::claude_session::set_test_process_names(None);
            }
        }
        let _reset = ResetNames;
        // shell (100, readable zsh) -> startup script (101, unreadable) -> Claude B (102).
        crate::claude_session::set_test_process_names(Some(HashMap::from([(
            100,
            b"zsh".to_vec(),
        )])));
        let places = HashMap::from([(1, (0, 0, 0))]);
        let res = save_move_ids(
            &status,
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (101, 100), (102, 101)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        let tab = &after["workspaces"][0]["tabs"][0];
        assert_eq!(tab["claude_session_id"], "conv-b");
        assert_eq!(
            tab["session_name"], "named-old",
            "unknown ancestry must keep the old tab name"
        );
        assert_eq!(
            tab["claude_name"],
            serde_json::json!({
                "conversation": "conv-a",
                "name": "named-old",
                "source": "given"
            }),
            "unknown ancestry must keep name owner on conv-a"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_in_outer_agent_past_unreadable_middle_keeps_outer_and_excludes_inner() {
        let dir = std::env::temp_dir().join(format!(
            "rusterm-move-point2-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        // Outer Claude A (101, started earlier) -> unreadable middle (102) -> inner Claude B (103, started later).
        fs::write(
            sessions_dir.join("101.json"),
            r#"{"sessionId":"conv-a","name":"Outer","startedAt":100}"#,
        )
        .unwrap();
        fs::write(
            sessions_dir.join("103.json"),
            r#"{"sessionId":"conv-b","name":"Inner","startedAt":200}"#,
        )
        .unwrap();
        let target = dir.join("workspaces.json");
        fs::write(
            &target,
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "selected": 0,
                "workspaces": [{
                    "name": "ws",
                    "tabs": [{
                        "folder": "/p",
                        "claude_session_id": "conv-a"
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let status: DaemonStatus = serde_json::from_value(serde_json::json!({
            "protocol_version": 1,
            "daemon_pid": 1,
            "uptime_secs": 1,
            "sessions": [{
                "id": 1,
                "workspace": "ws",
                "folder": "/p",
                "branch": null,
                "fallback": null,
                "pid": 100,
                "exit": null,
                "status": null,
                "user_input_seq": 0
            }],
            "layout": null
        }))
        .unwrap();
        struct ResetNames;
        impl Drop for ResetNames {
            fn drop(&mut self) {
                crate::claude_session::set_test_process_names(None);
            }
        }
        let _reset = ResetNames;
        crate::claude_session::set_test_process_names(Some(HashMap::from([
            (100, b"zsh".to_vec()),
            (101, b"claude".to_vec()),
        ])));
        let places = HashMap::from([(1, (0, 0, 0))]);
        let res = save_move_ids(
            &status,
            &target,
            &|_| places.clone(),
            &|_| Some(sessions_dir.clone()),
            Arc::new(|| vec![(100, 1), (101, 100), (102, 101), (103, 102)]),
            &|_| Vec::new(),
            Arc::new(|_| Some(0)),
        );
        assert_eq!(res, Ok(Vec::new()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        let tab = &after["workspaces"][0]["tabs"][0];
        assert_eq!(
            tab["claude_session_id"], "conv-a",
            "outer Claude A must stay the tab's conversation past an unreadable middle process"
        );
        assert!(
            tab.get("waiting_claude_session_id").is_none(),
            "inner B must not be in tab: {tab}"
        );
        assert!(
            tab.get("further_claude_session_ids").is_none(),
            "inner B must not be in tab: {tab}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_takes_the_effort_of_the_newer_tab() {
        let tab = |efforts: &str| -> SavedTab {
            let text =
                format!(r#"{{"folder":null,"claude_session_id":"x","claude_efforts":{efforts}}}"#);
            serde_json::from_str(&text).unwrap()
        };
        for (newer, level) in [(false, "low"), (true, "max")] {
            let mut mine = tab(r#"{"x":"low"}"#);
            merge_tab(&mut mine, &tab(r#"{"x":"max","y":"high"}"#), newer);
            assert_eq!(mine.claude_efforts["x"], level);
            assert_eq!(mine.claude_efforts["y"], "high");
        }
    }
}
