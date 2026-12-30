//! The window's part of the restart (#125). `restart.rs` holds the decisions;
//! this file holds what touches the system: the start stamp of a process, the
//! `open` that starts the new window, the token, and the channel folder.
//! Nothing here runs on the UI thread except a quick file write and a spawn.

use crate::names::{APP, CLI};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::claude_scan::ScanOutcome;
use crate::restart::{self, OldProcess};
use crate::restart_claude::{self, WouldEnd};
use crate::stop_check::{Ask, Stop};

/// How long the new window waits for the old one to close before it gives up.
pub(crate) const WAIT_FOR_OLD: Duration = Duration::from_secs(10);

/// The folder of this channel: `workspaces.json` and `restart.json` live there.
pub(crate) fn channel_dir(home: Option<&OsStr>) -> Option<PathBuf> {
    let home = home.filter(|home| !home.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support")
            .join(crate::instance_name()),
    )
}

/// The installed bundle this process runs from, if it runs from one.
pub(crate) fn current_bundle() -> Option<PathBuf> {
    bundle_of(&std::env::current_exe().ok()?)
}

/// The build as the plist names it: `<version>+<short sha>`.
pub(crate) fn current_build() -> String {
    let sha = crate::build_info::RUSTERM.git_sha.unwrap_or("");
    let short = match sha.get(..7) {
        Some(short) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => short,
        _ => "unknown",
    };
    format!("{}+{short}", env!("CARGO_PKG_VERSION"))
}

/// A token for one restart: unique per process and per moment.
pub(crate) fn new_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{:x}", std::process::id())
}

/// The start stamp of `pid`, or `None` when no such process answers.
pub(crate) fn start_time_of(pid: u32) -> Option<u64> {
    let out = Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then(|| restart::stamp(&text))
}

/// The bundle that `exe` runs from: `<bundle>.app/Contents/MacOS/<exe>`.
pub(crate) fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then(|| bundle.to_path_buf())
}

/// The bundle id of this channel.
pub(crate) fn bundle_id() -> &'static str {
    if crate::instance_name() == crate::names::CLI_PREVIEW {
        concat!("com.faberline.", crate::names::cli!(), ".preview")
    } else {
        concat!("com.faberline.", crate::names::cli!())
    }
}

/// Whether `bundle` is the app of this channel, by its own `Info.plist`.
pub(crate) fn of_this_channel(bundle: &Path) -> bool {
    plist_value(bundle, "CFBundleIdentifier").is_some_and(|id| id == bundle_id())
}

fn plist_value(bundle: &Path, key: &str) -> Option<String> {
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(bundle.join("Contents/Info.plist"))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Takes the one restart of this window. False while one runs.
pub(crate) fn claim() -> bool {
    !RESTARTING.with(|r| r.replace(true))
}

/// The restart of this window ended without closing it.
pub(crate) fn release() {
    RESTARTING.with(|r| r.set(false));
}

/// The process `pid`, as the marker names the old window.
pub(crate) fn process_identity(
    pid: u32,
    start_time_of: impl Fn(u32) -> Option<u64>,
) -> Result<OldProcess, String> {
    let started = start_time_of(pid).ok_or(concat!(
        crate::names::app!(),
        " cannot read when its own process started, so it does not restart. Try again."
    ))?;
    Ok(OldProcess { pid, started })
}

/// This process, as the marker names the old window.
pub(crate) fn this_process() -> Result<OldProcess, String> {
    process_identity(std::process::id(), start_time_of)
}

/// Starts the new window from `bundle` with `open`, and returns at once.
pub(crate) fn open_with(program: &Path, bundle: &Path, token: &str) -> Result<(), String> {
    Command::new(program)
        .arg("-n")
        .arg(bundle)
        .args(["--args", "--restart", token])
        .spawn()
        .map(drop)
        .map_err(|err| format!("could not open {APP}: {err}"))
}

/// The real `open`, for the installed bundle.
pub(crate) fn open_bundle(bundle: &Path, token: &str) -> Result<(), String> {
    open_with(Path::new("/usr/bin/open"), bundle, token)
}

/// The new window's start: it says it has started, then waits until the old
/// process is gone. Nothing reads the files or starts the control socket
/// before this returns.
pub(crate) fn arrive(dir: &Path, token: &str) -> Result<(), String> {
    restart::new_window_starts(dir, token)?;
    restart::wait_for_old_window(dir, token, start_time_of, WAIT_FOR_OLD)
}

/// The tab ids of a saved state, for the check after the new window attaches.
pub(crate) fn tab_ids(saved: &crate::store::Saved) -> BTreeSet<String> {
    let desks = std::iter::once(&saved.active).chain(saved.inactive.iter());
    desks
        .flat_map(|desk| &desk.workspaces)
        .flat_map(|workspace| &workspace.tabs)
        .filter_map(|tab| tab.tab_id.clone())
        .collect()
}

/// The arrival of this process as the new window: the folder and token of the
/// restart that started it. It is set before the window opens.
static ARRIVAL: std::sync::OnceLock<(PathBuf, String)> = std::sync::OnceLock::new();

/// The control request that waits for the answer of a restart.
pub(crate) type Pending = (
    std::sync::mpsc::SyncSender<crate::control::ControlResponse>,
    serde_json::Value,
);

/// The result of a restart that runs on a worker thread.
pub(crate) struct Done {
    pub result: Result<String, String>,
    /// rustermd was stopped, whether the restart went on or not.
    stopped: bool,
    pending: Option<Pending>,
}

#[cfg(test)]
impl Done {
    /// A restart that went well and that nobody waits for.
    pub(crate) fn went_well() -> Self {
        Self {
            result: Ok("token".to_owned()),
            stopped: false,
            pending: None,
        }
    }
}

/// What the window keeps for a restart: the way back from the worker thread.
struct Handle {
    done: weave_desktop::Sender<Done>,
    checked: weave_desktop::Sender<(u64, ScanOutcome)>,
}

thread_local! {
    static HANDLE: std::cell::RefCell<Option<Handle>> = const { std::cell::RefCell::new(None) };
}

/// Where this window keeps its tabs.
pub(crate) enum Keep {
    /// Nothing is kept: sample data.
    Nothing,
    /// There is a file, and why it cannot be written.
    Broken(String),
    Saver(std::rc::Weak<crate::store::Saver>),
}

/// How long a stop waits for the tabs to be written.
pub(crate) const FLUSH_WAIT: Duration = Duration::from_secs(5);

/// Sets where this window keeps its tabs.
pub(crate) fn keep(keep: Keep) {
    KEEP.with(|k| *k.borrow_mut() = keep);
}

thread_local! {
    static KEEP: std::cell::RefCell<Keep> = const { std::cell::RefCell::new(Keep::Nothing) };
    static FLUSHED: std::cell::RefCell<Option<weave_desktop::Sender<Flushed>>> =
        const { std::cell::RefCell::new(None) };
    static RESTARTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The answer of a write: the look it belongs to, what was written and how it
/// went.
pub(crate) type Flushed = (u64, Box<crate::store::Saved>, Result<(), String>);

/// Called by the window setup: the way the answer of a write comes back.
pub(crate) fn hear_flushes(flushed: weave_desktop::Sender<Flushed>) {
    FLUSHED.with(|f| *f.borrow_mut() = Some(flushed));
}

/// What happens to a write that is asked for.
pub(crate) enum Flush {
    /// Nothing is kept, so there is nothing to wait for.
    Nothing,
    Failed(String),
    /// The answer comes to the window.
    Asked,
}

/// Writes `saved` now, off the UI thread, for the look `seq`.
pub(crate) fn flush(seq: u64, saved: &crate::store::Saved) -> Flush {
    KEEP.with(|keep| match &*keep.borrow() {
        Keep::Nothing => Flush::Nothing,
        Keep::Broken(reason) => Flush::Failed(reason.clone()),
        Keep::Saver(saver) => {
            let (Some(saver), Some(answer)) =
                (saver.upgrade(), FLUSHED.with(|f| f.borrow().clone()))
            else {
                return Flush::Failed("the writer of the tabs has ended".to_owned());
            };
            let (done, result) = std::sync::mpsc::channel();
            saver.flush(saved.clone(), done);
            let saved = Box::new(saved.clone());
            std::thread::spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                let result = result.recv_timeout(FLUSH_WAIT).unwrap_or_else(|error| {
                    Err(match error {
                        RecvTimeoutError::Timeout => "writing them took too long",
                        RecvTimeoutError::Disconnected => "the writer of the tabs has ended",
                    }
                    .to_owned())
                });
                answer.send((seq, saved, result));
            });
            Flush::Asked
        }
    })
}

/// Called once by the window setup, on the UI thread.
pub(crate) fn install(
    done: weave_desktop::Sender<Done>,
    checked: weave_desktop::Sender<(u64, ScanOutcome)>,
) {
    HANDLE.with(|h| *h.borrow_mut() = Some(Handle { done, checked }));
}

/// The way an ended look for Claude sessions comes back to the UI thread.
pub(crate) fn check_sender() -> Option<weave_desktop::Sender<(u64, ScanOutcome)>> {
    HANDLE.with(|h| h.borrow().as_ref().map(|h| h.checked.clone()))
}

/// Called by `main` before the window opens. A new window waits here, before
/// it reads any file, until the old process is gone.
pub(crate) fn prepare(token: Option<&str>, dir: Option<PathBuf>) -> Result<(), String> {
    let Some(token) = token else {
        return Ok(());
    };
    let dir = dir.ok_or(concat!(crate::names::app!(), " cannot find its folder."))?;
    arrive(&dir, token)?;
    let _ = ARRIVAL.set((dir, token.to_owned()));
    Ok(())
}

/// The arrival of this process, if a restart started it.
pub(crate) fn arrival() -> Option<(PathBuf, String)> {
    ARRIVAL.get().cloned()
}

/// Checks the attach of a new window: the tabs it shows must be the saved
/// ones. The reason of a failure is for the window to show.
pub(crate) fn attach_on_arrival(
    saved: &BTreeSet<String>,
    running: BTreeSet<String>,
) -> Option<String> {
    let (dir, token) = arrival()?;
    check_attach(&dir, &token, saved, running)
}

/// The window of this process is gone. When a restart started it and it never
/// had its tabs, that restart has failed: it must not hold up the next one.
pub(crate) fn window_is_gone() {
    let Some((dir, token)) = arrival() else {
        return;
    };
    let waits =
        |marker: &restart::Marker| marker.token == token && marker.state == restart::State::Started;
    if restart::read_marker(&dir).as_ref().is_some_and(waits) {
        let reason = "the window was closed before the tabs were there";
        eprintln!("{CLI}: restart did not attach: {reason}");
        let failed = restart::State::Failed;
        if let Err(error) = restart::mark(&dir, &token, failed, Some(reason), 0) {
            eprintln!("{CLI}: {error}");
        }
    }
}

fn check_attach(
    dir: &Path,
    token: &str,
    saved: &BTreeSet<String>,
    running: BTreeSet<String>,
) -> Option<String> {
    match restart::attach_and_check(dir, token, saved, || Ok(running)) {
        Ok(count) => {
            eprintln!("{CLI}: restarted, {count} tabs attached");
            None
        }
        Err(reason) => {
            eprintln!("{CLI}: restart did not attach: {reason}");
            Some(reason)
        }
    }
}

fn describe(refusal: restart::Refusal, stopped: bool) -> String {
    use restart::Refusal;
    let said = match refusal {
        Refusal::AlreadyWaiting => {
            concat!(crate::names::app!(), " is already restarting.").to_owned()
        }
        Refusal::Cancelled => "The restart was cancelled.".to_owned(),
        Refusal::StopFailed(reason) | Refusal::OpenFailed(reason) => reason,
        Refusal::NotStarted => concat!(
            "The new ",
            crate::names::app!(),
            " window did not start. This window stays open."
        )
        .to_owned(),
    };
    if stopped {
        format!("{said} The tabs were stopped. Open {APP} again to resume them.")
    } else {
        said
    }
}

/// The folder the window writes `restart.json` and `dismissed-build.json` in.
/// A test never gets the folder of the user: it gets the one it sets, or none.
pub(crate) fn data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_DIR.with(|dir| dir.borrow().clone())
    }
    #[cfg(not(test))]
    {
        channel_dir(std::env::var_os("HOME").as_deref())
    }
}

#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Sets the folder of this test thread.
#[cfg(test)]
pub(crate) fn set_test_dir(dir: Option<PathBuf>) {
    TEST_DIR.with(|d| *d.borrow_mut() = dir);
}

/// One restart as the worker thread runs it. `open` starts the new window.
#[cfg(test)]
pub(crate) fn run_restart(
    dir: &Path,
    token: &str,
    start_timeout: Duration,
    open: impl FnOnce(&str) -> Result<(), String>,
    reply: Option<Pending>,
) -> Done {
    run_restart_as(dir, token, start_timeout, Plan::default(), open, reply)
}

/// What a restart does besides opening the new window.
#[derive(Default)]
pub(crate) struct Plan {
    /// Tabs would end, so the restart needs the user's yes.
    pub needs_confirm: bool,
    pub confirmed: bool,
    /// The rustermd to stop first.
    pub stop: Option<PathBuf>,
}

pub(crate) fn run_restart_as(
    dir: &Path,
    token: &str,
    start_timeout: Duration,
    plan: Plan,
    open: impl FnOnce(&str) -> Result<(), String>,
    reply: Option<Pending>,
) -> Done {
    let failed = |reason: String, pending| Done {
        result: Err(reason),
        stopped: false,
        pending,
    };
    let old = match this_process() {
        Ok(old) => old,
        Err(reason) => return failed(reason, reply),
    };
    // Held until this process ends when the restart goes on.
    let Some(lock) = restart::lock(dir) else {
        return failed(describe(restart::Refusal::AlreadyWaiting, false), reply);
    };
    let build = current_build();
    let window = restart::OldWindow {
        dir,
        old,
        build: &build,
        token,
        now_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        needs_confirm: plan.needs_confirm,
        stops_rustermd: plan.stop.is_some(),
        start_timeout,
    };
    let confirm = || plan.confirmed;
    let stopped = std::cell::Cell::new(false);
    let stop = || match &plan.stop {
        Some(socket) => {
            crate::daemon_upgrade::stop(socket)?;
            stopped.set(true);
            Ok(())
        }
        None => Ok(()),
    };
    let result = restart::request_restart(window, confirm, stop, open)
        .map(|marker| marker.token)
        .map_err(|refusal| describe(refusal, stopped.get()));
    if result.is_ok() {
        std::mem::forget(lock);
    }
    Done {
        result,
        stopped: stopped.get(),
        pending: reply,
    }
}

/// Starts the restart on a worker thread and returns at once. A failure before
/// the worker starts is answered at once, to `reply` if there is one.
pub(crate) fn start(reply: Option<Pending>) {
    start_as(Plan::default(), reply);
}

/// Returns whether a worker thread took the restart.
fn start_as(plan: Plan, reply: Option<Pending>) -> bool {
    let fail = |reply: Option<Pending>, reason: String| {
        if let Some((tx, id)) = reply {
            let _ = tx.send(crate::control::ControlResponse::err(id, reason));
        }
        false
    };
    let Some(bundle) = current_bundle() else {
        return fail(
            reply,
            concat!(
                "Restart needs the installed ",
                crate::names::app!(),
                " app."
            )
            .to_owned(),
        );
    };
    let Some(dir) = data_dir() else {
        return fail(
            reply,
            concat!(crate::names::app!(), " cannot find its folder.").to_owned(),
        );
    };
    let Some(done) = HANDLE.with(|h| h.borrow().as_ref().map(|h| h.done.clone())) else {
        return fail(
            reply,
            concat!(crate::names::app!(), " is not ready to restart.").to_owned(),
        );
    };
    if !claim() {
        return fail(
            reply,
            concat!(crate::names::app!(), " is already restarting.").to_owned(),
        );
    }
    let token = new_token();
    std::thread::spawn(move || {
        if !of_this_channel(&bundle) {
            done.send(Done {
                result: Err(
                    concat!("The installed app is not this ", crate::names::app!(), ".").to_owned(),
                ),
                stopped: false,
                pending: reply,
            });
            return;
        }
        done.send(run_restart_as(
            &dir,
            &token,
            restart::START_TIMEOUT,
            plan,
            |t| open_bundle(&bundle, t),
            reply,
        ));
    });
    true
}

/// What would end with this window now.
pub(crate) fn ending(
    state: crate::Shared,
    sessions: &std::rc::Rc<crate::sessions::Sessions>,
) -> WouldEnd {
    let login = state.0.with(|h| h.panel.login.is_some());
    let private = sessions.tty_jobs.borrow().len() + usize::from(login);
    restart_claude::would_end(
        sessions.is_daemon_connected(),
        sessions.live_session_count(),
        private,
    )
}

/// The restart button. It asks first when tabs would end. Returns how many.
pub(crate) fn press(
    state: crate::Shared,
    sessions: Option<&std::rc::Rc<crate::sessions::Sessions>>,
) -> usize {
    let (_, set_state) = state;
    set_state.update(|h| h.quit_dialog = None);
    let ending = sessions.map_or_else(WouldEnd::default, |s| ending(state, s));
    if ending.total() > 0 {
        set_state.update(|h| {
            h.restart_ask = Some(Ask::new(Stop::WouldEnd(ending)));
        });
        return ending.total();
    }
    start(None);
    0
}

/// "End N tabs and restart": the user said yes.
pub(crate) fn confirm_would_end((_, set_state): crate::Shared) {
    set_state.update(|h| h.restart_ask = None);
    let plan = Plan {
        needs_confirm: true,
        confirmed: true,
        stop: None,
    };
    start_as(plan, None);
}

/// The user confirmed: stop rustermd and restart into the installed build.
pub(crate) fn confirm_stop_all(
    (state, set_state): crate::Shared,
    sessions: &std::rc::Rc<crate::sessions::Sessions>,
) {
    // A second press must not undo what the first one set.
    if RESTARTING.with(std::cell::Cell::get) {
        // The tabs of the restart that is on its way run on.
        set_state.update(|h| {
            h.restart_ask = None;
            h.tabs_end(false);
        });
        return;
    }
    crate::apply_details((state, set_state), sessions);
    set_state.update(|h| {
        h.restart_ask = None;
        // The tabs end now; their Claude ids stay in the saved file.
        h.quit_confirmed = true;
    });
    let plan = Plan {
        needs_confirm: false,
        confirmed: true,
        stop: sessions.daemon_socket(),
    };
    if !start_as(plan, None) {
        set_state.update(|h| {
            h.quit_confirmed = false;
            h.tabs_end(false);
        });
    }
}

/// The restart finished, on the UI thread. On success the caller is answered
/// and this window closes; its saver writes the last state first. On failure
/// the window stays open.
pub(crate) fn finish(
    done: Done,
    shared: crate::Shared,
    sessions: &std::rc::Rc<crate::sessions::Sessions>,
) {
    let failed = done.result.as_ref().err().cloned();
    let stopped = done.stopped;
    if answer(done) {
        if let Some(dir) = data_dir() {
            if let Err(err) = shared.0.with(|h| h.msg_queue.save_for_restart(&dir)) {
                eprintln!("{CLI}: could not save queued messages for restart: {err}");
            }
            shared.0.with(|h| h.msg_queue.flush_persist());
        }
        // Also after a question whose stop did not come first.
        let ends = stopped || crate::resume_look::tabs_end_with_window(sessions);
        shared.1.update(|h| h.tabs_end(ends));
        crate::quit_detach(shared, sessions);
    } else {
        release();
        // Stopped tabs keep their saved ids; else the window is as it was.
        shared.1.update(|h| {
            h.quit_confirmed = stopped;
            h.tabs_end(stopped);
            h.restart_error = failed;
        });
    }
}

/// Answers the waiting caller. True when the window has to close.
pub(crate) fn answer(done: Done) -> bool {
    match done.result {
        Ok(token) => {
            if let Some((tx, id)) = done.pending {
                let body = serde_json::json!({ "state": "restarting", "token": token });
                let _ = tx.send(crate::control::ControlResponse::ok(id, body));
            }
            true
        }
        Err(reason) => {
            if let Some((tx, id)) = done.pending {
                let _ = tx.send(crate::control::ControlResponse::err(id, reason.clone()));
            }
            eprintln!("{CLI}: restart did not start: {reason}");
            false
        }
    }
}

/// A build to offer: its name, and whether rustermd has to be stopped for it.
type Offer = (String, bool);

/// Looks for an offer again and again until `tell` says that nobody listens.
fn watch(
    mut look: impl FnMut() -> Option<Offer>,
    mut tell: impl FnMut(Option<Offer>) -> bool,
    mut wait: impl FnMut() -> bool,
) {
    let (mut before, mut told) = (None, None);
    let mut same = restart::Stability::default();
    loop {
        let offer = look();
        if before.as_ref() != Some(&offer) {
            same = restart::Stability::default();
        }
        // True from the second look in a row that says the same.
        if same.poll(true) && offer != told {
            told.clone_from(&offer);
            if !tell(offer.clone()) {
                return;
            }
        }
        before = Some(offer);
        if !wait() {
            return;
        }
    }
}

/// The files of an install as they were: inode, size and time of the
/// `Info.plist` and of the executable.
type Stamp = [(u64, u64, i64, i64); 2];

/// What was checked of an install last, while its files stay as they are.
type Checked = Option<(Stamp, restart::InstalledBuild)>;

/// The build of a finished install at `bundle`. The program is run only after
/// no file of an install is left and its signature holds.
fn inspect(
    bundle: &Path,
    exe: &str,
    checked: &mut Checked,
    codesign: impl FnOnce() -> bool,
    probe: impl FnOnce() -> Option<restart::InstalledBuild>,
) -> Option<restart::InstalledBuild> {
    use std::os::unix::fs::MetadataExt;
    let macos = bundle.join("Contents/MacOS");
    let unfinished = std::fs::read_dir(&macos).map_or(true, |mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|e| {
                e.file_name().to_string_lossy().starts_with(concat!(
                    ".",
                    crate::names::cli!(),
                    ".tmp."
                ))
            })
        })
    });
    if unfinished {
        return None;
    }
    let stamp_of = |file: PathBuf| {
        let file = std::fs::metadata(file).ok()?;
        Some((file.ino(), file.size(), file.mtime(), file.mtime_nsec()))
    };
    let stamp = [
        stamp_of(bundle.join("Contents/Info.plist"))?,
        stamp_of(macos.join(exe))?,
    ];
    if let Some((of, built)) = checked {
        if *of == stamp {
            return Some(built.clone());
        }
    }
    if !codesign() {
        return None;
    }
    let built = probe()?;
    *checked = Some((stamp, built.clone()));
    Some(built)
}

/// How often the window looks for an installed build.
const UPDATE_EVERY: Duration = Duration::from_secs(20);

/// Looks, off the UI thread, for an installed build that is newer than the
/// running one. The answer goes back as the build to offer, or nothing.
pub(crate) fn check_update(tx: weave_desktop::Sender<Option<Offer>>) {
    // Only an installed app can be updated.
    if current_bundle().is_none() {
        return;
    }
    std::thread::spawn(move || {
        let mut checked = None;
        watch(
            move || installed_offer(&mut checked),
            |offer| {
                tx.send(offer);
                true
            },
            || {
                std::thread::sleep(UPDATE_EVERY);
                true
            },
        );
    });
}

fn installed_offer(checked: &mut Checked) -> Option<(String, bool)> {
    let bundle = current_bundle()?;
    if !of_this_channel(&bundle) {
        return None;
    }
    let plist_build = plist_value(&bundle, "CFBundleVersion")?;
    let running = current_build();
    if !restart::needs_probe(&plist_build, &running) {
        return None;
    }
    // The executable of a channel has its name.
    let exe = crate::instance_name();
    let built = inspect(
        &bundle,
        exe,
        checked,
        || {
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(&bundle)
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        },
        || crate::build_info::probe_installed(&bundle.join("Contents/MacOS").join(exe)),
    )?;
    let facts = restart::gather_install_facts(
        &bundle,
        exe,
        &plist_build,
        Some(&built),
        true,
        SystemTime::now(),
    );
    if !restart::install_complete(&facts) {
        return None;
    }
    let installed = built;
    let dismissed = data_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join(restart::DISMISSED_FILE)).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v["build"].as_str().map(str::to_owned));
    let protocol = crate::daemon::DAEMON_PROTOCOL_VERSION;
    match restart::notice_for(&installed, &running, protocol, dismissed.as_deref()) {
        restart::Notice::Normal => Some((restart::key(&installed), false)),
        restart::Notice::StopAll => Some((restart::key(&installed), true)),
        restart::Notice::None => None,
    }
}

/// "Later": the build is not offered again, and the file says which.
pub(crate) fn dismiss_update(build: &str) {
    let Some(dir) = data_dir() else {
        return;
    };
    let body = serde_json::json!({ "build": build }).to_string();
    let _ = std::fs::write(dir.join(restart::DISMISSED_FILE), body);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rusterm-rw-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_bundle_is_the_one_whose_binary_runs() {
        let bundle = |exe: &str| bundle_of(Path::new(exe));
        assert_eq!(
            bundle("/a/Rusterm.app/Contents/MacOS/rusterm"),
            Some(PathBuf::from("/a/Rusterm.app"))
        );
        assert_eq!(bundle("/a/Other.app/target/debug/rusterm"), None);
        assert_eq!(bundle("/a/Rusterm.app/Contents/Resources/rusterm"), None);
        assert_eq!(bundle("/usr/local/bin/rusterm"), None);
        assert_eq!(bundle_id(), "com.faberline.rusterm");
    }

    #[test]
    fn a_bundle_of_the_other_channel_is_not_this_one() {
        let dir = scratch("channel");
        let plist = |id: &str| {
            std::fs::create_dir_all(dir.join("Contents")).unwrap();
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{id}</string></dict></plist>"
            );
            std::fs::write(dir.join("Contents/Info.plist"), body).unwrap();
        };
        plist("com.faberline.rusterm");
        assert!(of_this_channel(&dir));
        plist("com.faberline.rusterm.preview");
        assert!(!of_this_channel(&dir));
    }

    #[test]
    fn a_build_is_offered_once_two_looks_in_a_row_find_it() {
        let a = || Some(("a".to_owned(), false));
        let b = || Some(("b".to_owned(), true));
        // Nothing, a new build, the same three times, another one, gone.
        let mut looks = vec![None, a(), a(), a(), b(), b(), None, None].into_iter();
        let mut left = 8;
        let mut told = Vec::new();
        watch(
            || looks.next().unwrap(),
            |offer| {
                told.push(offer);
                true
            },
            || {
                left -= 1;
                left > 0
            },
        );
        assert_eq!(told, vec![a(), b(), None]);
    }

    fn install(name: &str) -> PathBuf {
        let dir = scratch(name);
        std::fs::create_dir_all(dir.join("Contents/MacOS")).unwrap();
        std::fs::write(dir.join("Contents/Info.plist"), "plist").unwrap();
        std::fs::write(dir.join("Contents/MacOS/rusterm"), "binary").unwrap();
        dir
    }

    fn built() -> restart::InstalledBuild {
        restart::InstalledBuild {
            version: "0.7.0".to_owned(),
            git_sha: "a".repeat(40),
            protocol: Some(2),
        }
    }

    #[test]
    fn an_unfinished_or_unsigned_install_is_never_run() {
        let bundle = install("unrun");
        let ran = std::cell::Cell::new(false);
        let probe = || {
            ran.set(true);
            Some(built())
        };
        let mut checked = None;
        assert!(inspect(&bundle, "rusterm", &mut checked, || false, probe).is_none());
        std::fs::write(bundle.join("Contents/MacOS/.rusterm.tmp.1"), "half").unwrap();
        assert!(inspect(&bundle, "rusterm", &mut checked, || true, probe).is_none());
        assert!(!ran.get());
        std::fs::remove_file(bundle.join("Contents/MacOS/.rusterm.tmp.1")).unwrap();
        assert!(inspect(&bundle, "rusterm", &mut checked, || true, probe).is_some());
        assert!(ran.get());
    }

    #[test]
    fn an_install_that_did_not_change_is_checked_once() {
        let bundle = install("cached");
        let runs = std::cell::Cell::new(0);
        let mut checked = None;
        let mut look = || {
            inspect(
                &bundle,
                "rusterm",
                &mut checked,
                || {
                    runs.set(runs.get() + 1);
                    true
                },
                || Some(built()),
            )
        };
        assert_eq!(look(), Some(built()));
        assert_eq!(look(), Some(built()));
        assert_eq!(runs.get(), 1);
        std::fs::write(bundle.join("Contents/MacOS/rusterm"), "another binary").unwrap();
        assert_eq!(look(), Some(built()));
        assert_eq!(runs.get(), 2);
    }

    #[test]
    fn one_restart_runs_in_a_window_at_a_time() {
        assert!(claim());
        assert!(!claim());
        release();
        assert!(claim());
        release();
    }

    #[test]
    fn a_process_whose_start_cannot_be_read_does_not_restart() {
        assert!(process_identity(4120, |_| None)
            .unwrap_err()
            .contains("start"));
        assert_eq!(
            process_identity(4120, |_| Some(9)).unwrap(),
            OldProcess {
                pid: 4120,
                started: 9
            }
        );
    }

    #[test]
    fn a_restart_that_stopped_the_tabs_says_so() {
        let refusal = || restart::Refusal::NotStarted;
        assert!(!describe(refusal(), false).contains("stopped"));
        let said = describe(refusal(), true);
        assert!(
            said.contains("The tabs were stopped. Open Rusterm again to resume them."),
            "{said}"
        );
    }

    #[test]
    fn the_channel_folder_is_under_application_support_of_this_channel() {
        let dir = channel_dir(Some(OsStr::new("/Users/someone"))).unwrap();
        assert!(dir.ends_with(format!(
            "Library/Application Support/{}",
            crate::instance_name()
        )));
        assert_eq!(channel_dir(Some(OsStr::new(""))), None);
        assert_eq!(channel_dir(None), None);
    }

    #[test]
    fn the_build_has_the_plist_form() {
        let build = current_build();
        let (version, short) = build.split_once('+').unwrap();
        assert_eq!(version, env!("CARGO_PKG_VERSION"));
        assert!(short == "unknown" || short.len() == 7, "{build}");
    }

    #[test]
    fn tokens_differ() {
        assert_ne!(new_token(), new_token());
    }

    #[test]
    fn this_process_has_a_start_stamp_and_a_missing_pid_has_none() {
        assert_ne!(this_process().unwrap().started, 0);
        assert_eq!(
            start_time_of(this_process().unwrap().pid),
            Some(this_process().unwrap().started)
        );
        assert_eq!(start_time_of(4_000_000_000), None);
    }

    #[test]
    fn open_gets_the_bundle_and_the_token_and_returns_at_once() {
        let dir = scratch("open");
        let log = dir.join("args.txt");
        let stub = dir.join("open");
        std::fs::write(
            &stub,
            // The file is there well before its content, as on a busy machine.
            format!(
                "#!/bin/sh\n{{ /bin/sleep 0.3; echo \"$@\"; }} > {}\n",
                log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        open_with(&stub, Path::new("/Applications/Test.app"), "tok-9").unwrap();
        // `echo` ends its line, so a line end says that all of it is there.
        // The limit only ends a run in which the stand-in never writes.
        let until = std::time::Instant::now() + Duration::from_secs(30);
        let args = loop {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.ends_with('\n') || std::time::Instant::now() >= until {
                break text;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            args.trim(),
            "-n /Applications/Test.app --args --restart tok-9"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_program_that_is_missing_is_an_error_not_a_panic() {
        assert!(open_with(Path::new("/nonexistent/open"), Path::new("/x.app"), "t").is_err());
    }

    fn channel() -> (
        Pending,
        std::sync::mpsc::Receiver<crate::control::ControlResponse>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        ((tx, serde_json::json!(7)), rx)
    }

    #[test]
    fn a_window_that_cannot_be_opened_answers_the_error_and_stays() {
        let dir = scratch("open-fails");
        let (reply, answers) = channel();
        let done = run_restart(
            &dir,
            "tok",
            Duration::from_millis(100),
            |_| Err("no open".to_owned()),
            Some(reply),
        );
        assert!(!answer(done), "the window stays open");
        let response = answers.try_recv().unwrap();
        assert!(!response.ok);
        assert_eq!(response.error.as_deref(), Some("no open"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_started_new_window_answers_the_token_and_closes_this_one() {
        let dir = scratch("started");
        let (reply, answers) = channel();
        let writer = dir.clone();
        let done = run_restart(
            &dir,
            "tok",
            Duration::from_secs(2),
            |token| restart::new_window_starts(&writer, token).map(drop),
            Some(reply),
        );
        assert!(answer(done), "the window closes");
        let response = answers.try_recv().unwrap();
        assert!(response.ok, "{:?}", response.error);
        assert_eq!(response.result.unwrap()["token"], "tok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outside_an_app_bundle_a_restart_is_refused_at_once() {
        let (reply, answers) = channel();
        start(Some(reply));
        let response = answers.try_recv().expect("answered before a thread starts");
        assert!(response.error.unwrap().contains("installed Rusterm app"));
    }

    #[test]
    fn a_window_without_a_token_does_not_arrive() {
        assert_eq!(prepare(None, None), Ok(()));
        assert!(arrival().is_none());
        assert!(prepare(Some("tok"), None).is_err());
    }

    #[test]
    fn a_test_has_no_folder_unless_it_sets_one() {
        set_test_dir(None);
        assert_eq!(data_dir(), None);
        let dir = scratch("dismiss");
        set_test_dir(Some(dir.clone()));
        dismiss_update("9.9.9+abc1234");
        set_test_dir(None);
        let text = std::fs::read_to_string(dir.join(restart::DISMISSED_FILE)).unwrap();
        assert!(text.contains("9.9.9+abc1234"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wait_for_the_old_window_is_ten_seconds() {
        assert_eq!(WAIT_FOR_OLD, Duration::from_secs(10));
    }

    #[test]
    fn a_failed_attach_gives_the_window_its_reason() {
        let dir = scratch("attach");
        let old = this_process().unwrap();
        restart::begin(&dir, old, "0+a", "tok", 1_700_000_000).unwrap();
        let saved = BTreeSet::from(["1".to_owned()]);
        let running = BTreeSet::from(["2".to_owned()]);
        let reason = check_attach(&dir, "tok", &saved, running).unwrap();
        assert!(reason.contains("differ"), "{reason}");
        assert_eq!(check_attach(&dir, "tok", &saved, saved.clone()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
