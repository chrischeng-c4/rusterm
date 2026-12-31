//! Automatic `rush --daemon` supervision, multi-agent env/shim injection, and
//! `rpc.sock` telemetry/gate client matching Frozen Contract v1.

use crate::names::CLI;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::build_info::limit;
use crate::live::SessionId;
use crate::terminal::SpawnOptions;

#[path = "rush_supervisor.rs"]
mod supervisor;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const RPC_TIMEOUT: Duration = Duration::from_millis(500);
/// The longest wait for one status answer. In the app [`RPC_TIMEOUT`] is shorter.
const STATUS_LIMIT: Duration = Duration::from_secs(5);
/// The longest socket path macOS takes: `sun_path` holds 104 bytes with the
/// NUL at the end.
const SOCKET_PATH_MAX: usize = 103;
/// How often the shims and the daemon are checked while tabs run.
pub(crate) const REPAIR_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const SHIM_NAMES: [&str; 5] = ["rush-agent", "rush", "sh", "bash", "zsh"];

/// Full telemetry & concurrency gate snapshot returned by `rush --daemon`
/// on `rpc.sock` for `{"op":"status"}\n` (Frozen Contract v1).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    #[serde(default)]
    pub build: serde_json::Value,
    #[serde(default)]
    pub state_ok: bool,
    #[serde(default)]
    pub candidate: bool,
    #[serde(default)]
    pub sync_state: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub daemon_pid: u32,
    #[serde(default)]
    pub uptime_secs: u64,
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub rush_inproc_calls: u64,
    #[serde(default)]
    pub rush_daemon_calls: u64,
    #[serde(default)]
    pub rush_ext_calls: u64,
    #[serde(default)]
    pub fallback_zsh_calls: u64,
    #[serde(default)]
    pub fallback_bash_calls: u64,
    #[serde(default)]
    pub fallback_sh_calls: u64,
    #[serde(default)]
    pub blocked_calls: u64,
    #[serde(default)]
    pub m1_no_shell_pct: f64,
    #[serde(default)]
    pub m2_inproc_pct: f64,
    #[serde(default)]
    pub total_cpu_us: u64,
    #[serde(default)]
    pub total_wall_us: u64,
    #[serde(default)]
    pub estimated_saved_cpu_us: u64,
    #[serde(default)]
    pub gate_limit: usize,
    #[serde(default)]
    pub gate_active: usize,
    #[serde(default)]
    pub gate_queued: usize,
    #[serde(default)]
    pub total_gate_wait_us: u64,
    #[serde(default)]
    pub sessions: Vec<SessionTelemetry>,
    #[serde(default)]
    pub top_forms: Vec<FormTelemetry>,
    #[serde(default)]
    pub top_fallbacks: Vec<FallbackTelemetry>,
}

impl TelemetrySnapshot {
    /// Active command count for a given session ID string.
    pub fn active_cmds_for(&self, session_id: &str) -> usize {
        self.sessions
            .iter()
            .find(|s| s.id == session_id)
            .map_or(0, |s| s.active_cmds)
    }

    /// Whether debug tracing is enabled for a given session ID string.
    pub fn debug_trace_for(&self, session_id: &str) -> bool {
        self.sessions
            .iter()
            .find(|s| s.id == session_id)
            .is_some_and(|s| s.debug_trace)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTelemetry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub active_cmds: usize,
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub debug_trace: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormTelemetry {
    #[serde(default)]
    pub form: String,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub total_cpu_us: u64,
    #[serde(default)]
    pub total_wall_us: u64,
    #[serde(default)]
    pub max_wall_us: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackTelemetry {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub count: u64,
}

/// Summary fields visible when the Telemetry Panel is closed. Used to avoid
/// waking Weave on background stat changes that affect nothing on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
struct VisibleSummary {
    sync_state: String,
    daemon_pid: u32,
    m1_rounded: i64,
    gate_active: usize,
    gate_limit: usize,
    gate_queued: usize,
    active_by_session: Vec<(String, usize)>,
}

impl VisibleSummary {
    fn of(snap: &TelemetrySnapshot) -> Self {
        let mut active_by_session: Vec<(String, usize)> = snap
            .sessions
            .iter()
            .filter(|s| s.active_cmds > 0)
            .map(|s| (s.id.clone(), s.active_cmds))
            .collect();
        active_by_session.sort();
        Self {
            sync_state: snap.sync_state.clone(),
            daemon_pid: snap.daemon_pid,
            m1_rounded: snap.m1_no_shell_pct.round() as i64,
            gate_active: snap.gate_active,
            gate_limit: snap.gate_limit,
            gate_queued: snap.gate_queued,
            active_by_session,
        }
    }
}

/// Returns true when `program` looks like a `rush` binary (not `/bin/sh`, etc.).
pub(crate) fn is_rush_program(program: &Path) -> bool {
    program
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == "rush" || name.starts_with("rush-"))
}

/// Whether `exe` is a test program of Cargo (`target/<profile>/deps/<name>`).
/// Integration tests get the library without `cfg(test)`, so this is how they
/// are told apart from the app.
fn is_test_program(exe: &Path) -> bool {
    exe.parent().is_some_and(|dir| dir.ends_with("deps"))
}

/// The folders for this user, or `None` without a `HOME`.
///
/// Nothing that a running tab depends on is in `/tmp`: a restart empties it,
/// and macOS removes old files from it.
///
/// Each test gets a folder of its own, so that none of them can change the
/// shims that real tabs run.
pub(crate) fn default_dirs() -> Option<RushDirs> {
    if cfg!(test) || std::env::current_exe().is_ok_and(|exe| is_test_program(&exe)) {
        let thread: String = format!("{:?}", thread::current().id())
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        let name = format!("hgr-{}-{thread}", std::process::id());
        return Some(RushDirs::under(std::env::temp_dir().join(name)));
    }
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(RushDirs::for_home(Path::new(&home)).usable())
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Where the bridge keeps what running sessions depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RushDirs {
    /// Holds `shims/`.
    pub root: PathBuf,
    /// The `--dir` of `rush --daemon`: sockets, lock and statistics.
    pub daemon: PathBuf,
    /// The `root` of the versions up to 0.9.2. Tabs that they opened have it in
    /// their environment.
    pub former: Option<PathBuf>,
    /// Why `root` is not below the home folder. Settings shows it.
    pub problem: Option<String>,
}

impl RushDirs {
    /// Everything below `root`.
    pub(crate) fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            daemon: root.clone(),
            root,
            former: None,
            problem: None,
        }
    }

    /// The folders of the user with this home folder.
    ///
    /// What a tab executes, the shims and the copies of `rush` behind them, is
    /// below `~/.<channel>/rush`: a sandbox of an agent can forbid to read
    /// `~/Library/Application Support`, and a restart empties `/tmp` (#456).
    /// The sockets and the data of the daemon stay in
    /// `~/Library/Application Support/<channel>/rush`, as a command runs
    /// without them. `rush` takes one `--dir` for the daemon, so when the
    /// socket path there is too long, it is `~/.<channel>/rush` too. When that
    /// is too long as well, it stays, and `rush` uses its `rpc.fifo`.
    pub(crate) fn for_home(home: &Path) -> Self {
        Self::for_channel(home, crate::instance_name())
    }

    /// The folders of the channel `name` (`rusterm` or `rusterm-preview`), so
    /// that the two never share a shim or a Rush daemon.
    pub(crate) fn for_channel(home: &Path, name: &str) -> Self {
        let data = home
            .join("Library/Application Support")
            .join(name)
            .join("rush");
        let own = home.join(format!(".{name}/rush"));
        let fits = |dir: &Path| dir.join("rpc.sock").as_os_str().len() <= SOCKET_PATH_MAX;
        let daemon = if !fits(&data) && fits(&own) {
            own.clone()
        } else {
            data.clone()
        };
        Self {
            root: own,
            daemon,
            former: Some(data),
            problem: None,
        }
    }

    /// These folders, or the former ones when what is at `root` cannot be used.
    /// What is below the home folder is used when `~/.<channel>`, its `rush`
    /// and `shims` are folders of this user or are not there yet. A tab must
    /// not lose its shims because one of them cannot be used. Nothing is made.
    pub(crate) fn usable(self) -> Self {
        let Some(data) = self.former.clone() else {
            return self;
        };
        let Some(hidden) = self.root.parent() else {
            return self;
        };
        let home = hidden.parent().unwrap_or(hidden);
        let blocked = [hidden.to_path_buf(), self.root.clone(), self.shims()]
            .iter()
            .find_map(|path| {
                let why = in_the_way(path)?;
                let below = path.strip_prefix(home).unwrap_or(path);
                Some(format!("Old shim folder · ~/{} {why}", below.display()))
            });
        match blocked {
            None => self,
            Some(problem) => Self {
                problem: Some(problem),
                ..Self::under(data)
            },
        }
    }

    pub(crate) fn shims(&self) -> PathBuf {
        self.root.join("shims")
    }
}

/// Why `path` cannot be a folder of Rusterm, or `None` when it can, or when
/// there is nothing at it.
fn in_the_way(path: &Path) -> Option<&'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        // Something above it is in the way, and that one is named.
        Err(_) => return Some("cannot be read"),
    };
    if meta.file_type().is_symlink() {
        Some("is a link")
    } else if !meta.is_dir() {
        Some("is not a folder")
    } else {
        // SAFETY: geteuid has no preconditions.
        (meta.uid() != unsafe { libc::geteuid() }).then_some("is of another user")
    }
}

/// A folder of commands that this app or the old one put into the `PATH` of a
/// tab: `shims`, or one of the old app (docs/rename.md, 2.5).
fn is_rusterm_shims(path: &Path, shims: &Path) -> bool {
    path == shims || is_former_shims(path, shims) || is_tmp_shims(path) || is_of_an_old_tab(path)
}

/// Where versions up to 0.9.2 had the shims of the channel of `shims`, which is
/// `<home>/.<channel>/rush/shims` (#456).
fn is_former_shims(path: &Path, shims: &Path) -> bool {
    let hidden = shims.parent().and_then(Path::parent);
    let channel = hidden
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix('.'));
    match (hidden.and_then(Path::parent), channel) {
        (Some(home), Some(channel)) => {
            path == home
                .join("Library/Application Support")
                .join(channel)
                .join("rush/shims")
        }
        _ => false,
    }
}

/// The names of a folder and of those above it.
fn names_upwards(path: &Path) -> impl Iterator<Item = &str> {
    path.ancestors()
        .map(|folder| folder.file_name().and_then(OsStr::to_str).unwrap_or(""))
}

/// `/tmp/<program>-rush-<uid>/shims`, where versions before the state folder
/// had them.
fn is_tmp_shims(path: &Path) -> bool {
    let mut names = names_upwards(path);
    names.next() == Some("shims")
        && names.next().is_some_and(|name| {
            [crate::names::CLI, crate::names::OLD.cli]
                .iter()
                .any(|cli| name.starts_with(&format!("{cli}-rush-")))
        })
}

/// A folder of the old app. It is known by its place, as its home folder does
/// not have to be the one of this process.
fn is_of_an_old_tab(path: &Path) -> bool {
    let old = crate::names::OLD.cli;
    let preview = format!("{old}-preview");
    let hidden = |name: &str| {
        name.strip_prefix('.')
            .is_some_and(|name| name == old || name == preview)
    };
    let names: Vec<&str> = names_upwards(path).take(4).collect();
    match names[..] {
        ["shims", "rush", channel, above] => {
            hidden(channel)
                || (above == "Application Support" && (channel == old || channel == preview))
        }
        ["bin", _, "profiles", home] => hidden(home),
        ["preview-bin", home, ..] => hidden(home),
        _ => false,
    }
}

/// What a start from a tab of the old app changes in its environment, before
/// anything reads it: the settings that lead to the rush of the old app.
/// Every tab inherits from this process, also one that does not run rush.
/// Settings of the user stay.
#[must_use]
pub fn without_old_tab(
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let old_tmp = format!("{}-rush-", crate::names::OLD.cli);
    let of_old = |shims: &Path| {
        let mut names = names_upwards(shims);
        is_of_an_old_tab(shims)
            || (names.next() == Some("shims")
                && names.next().is_some_and(|name| name.starts_with(&old_tmp)))
    };
    let mut changes = Vec::new();
    let mut forget = |name: &'static str, shims: &dyn Fn(PathBuf) -> PathBuf| {
        if inherited(name).is_some_and(|value| of_old(&shims(value.into()))) {
            changes.push((name, None));
        }
    };
    forget("RUSH_SHIM_DIR", &|dir| dir);
    forget("RUSH_DAEMON_DIR", &|dir| dir.join("shims"));
    forget("CLAUDE_CODE_SHELL_PREFIX", &|program| {
        program.parent().map(Path::to_owned).unwrap_or_default()
    });
    if let Some(path) = inherited("PATH") {
        let all: Vec<PathBuf> = std::env::split_paths(&path).collect();
        let kept: Vec<&PathBuf> = all.iter().filter(|dir| !of_old(dir)).collect();
        if kept.len() < all.len() {
            // Entries that came out of `split_paths` hold no separator.
            let path = std::env::join_paths(kept).unwrap_or_default();
            changes.push(("PATH", Some(path)));
        }
    }
    changes
}

/// `path` without the rusterm shim folders, and whether it had any.
fn without_shims(path: &OsStr, shims: &Path) -> (OsString, bool) {
    let all: Vec<PathBuf> = std::env::split_paths(path).collect();
    let kept: Vec<&PathBuf> = all
        .iter()
        .filter(|entry| !is_rusterm_shims(entry, shims))
        .collect();
    if kept.len() == all.len() {
        return (path.to_os_string(), false);
    }
    // Entries that came out of `split_paths` hold no separator.
    let joined = std::env::join_paths(kept).unwrap_or_default();
    (joined, true)
}

/// Keeps a fallback tab clear of rusterm shim settings that `inherited` names,
/// for example when rusterm itself was started from a rush tab. Settings of
/// the user stay.
pub(crate) fn fallback_env(
    options: &mut SpawnOptions,
    dirs: &RushDirs,
    inherited: impl Fn(&str) -> Option<OsString>,
) {
    let shims = dirs.shims();
    let ours = |name: &str| {
        inherited(name).is_some_and(|value| {
            Path::new(&value)
                .parent()
                .is_some_and(|parent| is_rusterm_shims(parent, &shims))
        })
    };
    let shim_dir =
        inherited("RUSH_SHIM_DIR").is_some_and(|value| is_rusterm_shims(Path::new(&value), &shims));
    if ours("CLAUDE_CODE_SHELL_PREFIX") {
        options.env_remove.push("CLAUDE_CODE_SHELL_PREFIX".into());
    }
    if shim_dir {
        options.env_remove.push("RUSH_SHIM_DIR".into());
        options.env_remove.push("RUSH_DAEMON_DIR".into());
    }
    if let Some(path) = inherited("PATH") {
        let (path, changed) = without_shims(&path, &shims);
        if changed {
            options.env.push(("PATH".into(), path));
        }
    }
}

/// Creates `<runtime_dir>` (`0700`) and `<runtime_dir>/shims` (`0700`) with
/// symlinks `rush-agent`, `rush`, `sh`, `bash`, `zsh` -> `rush_program`. A link that
/// points elsewhere is replaced in one step, so a running tab always finds it.
pub(crate) fn setup_shims(runtime_dir: &Path, rush_program: &Path) -> io::Result<PathBuf> {
    ensure_private_dir(runtime_dir)?;
    let shims_dir = runtime_dir.join("shims");
    // A rush found in the shim folder would make each link point at itself.
    if rush_program.parent() == Some(shims_dir.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is in the shim folder", rush_program.display()),
        ));
    }
    ensure_private_dir(&shims_dir)?;
    for name in SHIM_NAMES {
        let link = shims_dir.join(name);
        if fs::read_link(&link).is_ok_and(|target| target == rush_program) {
            continue;
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let fresh = shims_dir.join(format!(".{name}-{}-{seq}", std::process::id()));
        symlink(rush_program, &fresh)?;
        fs::rename(&fresh, &link).inspect_err(|_| {
            let _ = fs::remove_file(&fresh);
        })?;
    }
    Ok(shims_dir)
}

/// Tabs that a version up to 0.9.2 opened run the shims of the former folder.
/// They keep getting the newest `rush`, where that folder is there. It is never
/// made and nothing in it is removed: it can go when no tab of such a version
/// runs.
fn update_former_shims(dirs: &RushDirs, rush_program: &Path) {
    let Some(former) = &dirs.former else { return };
    if !fs::symlink_metadata(former.join("shims")).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    if let Err(err) = setup_shims(former, rush_program) {
        eprintln!("{CLI}: cannot update the shims of older tabs: {err}");
    }
}

/// Brings the shims and the daemon up to date. An error means that tabs must
/// not be pointed at the shims.
fn repair(dirs: &RushDirs, rush_program: &Path, daemon: &Mutex<bool>) -> io::Result<()> {
    let runs = fs::metadata(rush_program)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    if !runs {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not an executable file", rush_program.display()),
        ));
    }
    setup_shims(&dirs.root, rush_program)?;
    update_former_shims(dirs, rush_program);
    // A supervisor that hands the daemon over starts the next one itself, and
    // one started here would take its place.
    match daemon.try_lock() {
        Err(TryLockError::WouldBlock) => return Ok(()),
        Ok(hands_over) if *hands_over => return Ok(()),
        _ => {}
    }
    // The shims work without a daemon, so this is not an error of the tab.
    match ensure_private_dir(&dirs.daemon) {
        Ok(()) => ensure_daemon(&dirs.daemon, rush_program),
        Err(err) => eprintln!("{CLI}: cannot make {}: {err}", dirs.daemon.display()),
    }
    Ok(())
}

/// Injects Frozen Contract v1 multi-agent environment variables into `options`.
pub(crate) fn inject_env(
    options: &mut SpawnOptions,
    session_id: SessionId,
    runtime_dir: &Path,
    shims_dir: &Path,
    rush_program: &Path,
    inherited_path: Option<&OsStr>,
    login_shell: Option<&OsStr>,
) {
    let login = login_shell
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsStr::new("/bin/zsh"));
    let mut new_path = OsString::from(shims_dir);
    if let Some(rest) = inherited_path {
        // Shim folders of an outer tab, this one included, are not repeated.
        let (rest, _) = without_shims(rest, shims_dir);
        if !rest.is_empty() {
            new_path.push(":");
            new_path.push(rest);
        }
    }
    options.env.push((
        OsString::from(crate::names::var!("SESSION_ID")),
        OsString::from(session_id.to_string()),
    ));
    // The interactive shell consumes this before reading startup files. Never
    // interpolate workspace names, repository data or PTY output into it.
    let plain = options
        .env
        .iter()
        .any(|(name, value)| name == crate::names::var!("AGENT_CONTEXT") && value == "0");
    if !plain {
        options.env.push((
            OsString::from(crate::names::var!("AGENT_BRIEF")),
            OsString::from(crate::cli::AGENT_BRIEF),
        ));
    }
    options.env.push((
        OsString::from("RUSH_DAEMON_DIR"),
        runtime_dir.as_os_str().to_os_string(),
    ));
    options.env.push((
        OsString::from("CLAUDE_CODE_SHELL_PREFIX"),
        shims_dir.join("rush-agent").into_os_string(),
    ));
    options
        .env
        .push((OsString::from("RUSH_LOGIN_SHELL"), login.to_os_string()));
    options.env.push((
        OsString::from("SHELL"),
        rush_program.as_os_str().to_os_string(),
    ));
    options.env.push((
        OsString::from("RUSH_SHIM_DIR"),
        shims_dir.as_os_str().to_os_string(),
    ));
    options.env.push((OsString::from("PATH"), new_path));
}

struct UnlinkGuard(PathBuf);

impl Drop for UnlinkGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

fn mkfifo_0600(path: &Path) -> io::Result<()> {
    let cpath = path_cstring(path)?;
    // SAFETY: `cpath` is a valid NUL-terminated path string.
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_fifo(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let cpath = path_cstring(path)?;
    // SAFETY: `cpath` is a valid NUL-terminated path string.
    let fd = unsafe { libc::open(cpath.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_fifo_wronly_nonblock(path: &Path) -> io::Result<File> {
    open_fifo(path, libc::O_WRONLY | libc::O_NONBLOCK)
}

#[cfg(test)]
fn open_fifo_rdwr(path: &Path) -> io::Result<File> {
    open_fifo(path, libc::O_RDWR)
}

fn rpc_roundtrip(runtime_dir: &Path, request: &serde_json::Value) -> io::Result<String> {
    let sock = runtime_dir.join("rpc.sock");
    let line = request.to_string();
    // macOS does not always tell a client that the other end is gone, and the
    // client then waits for all of its limit (#280). A status question changes
    // nothing and can be asked again, so it never waits long, also in a test
    // that gives every other answer a long time. A request that changes
    // something keeps the whole limit and is not sent again for want of an
    // answer: it can have been done, and a second one can meet a daemon in
    // another state.
    let mut wait = limit(RPC_TIMEOUT);
    if request["op"] == "status" {
        wait = wait.min(STATUS_LIMIT);
    }
    match rpc_roundtrip_uds(&sock, &line, wait) {
        Ok(resp) => Ok(resp),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
            ) && runtime_dir.join("rpc.fifo").exists() =>
        {
            rpc_roundtrip_fifo(runtime_dir, request, wait)
        }
        Err(err) => Err(err),
    }
}

fn rpc_roundtrip_uds(sock: &Path, request_line: &str, wait: Duration) -> io::Result<String> {
    let stream = UnixStream::connect(sock)?;
    let _ = stream.set_read_timeout(Some(wait));
    let _ = stream.set_write_timeout(Some(wait));
    rpc_on_stream(stream, request_line)
}

fn rpc_roundtrip_fifo(
    runtime_dir: &Path,
    request: &serde_json::Value,
    wait: Duration,
) -> io::Result<String> {
    static FIFO_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = FIFO_SEQ.fetch_add(1, Ordering::Relaxed);
    let reply_name = format!("reply-{}-{seq}.fifo", std::process::id());
    let reply_path = runtime_dir.join(&reply_name);
    let _ = fs::remove_file(&reply_path);
    mkfifo_0600(&reply_path)?;
    let _guard = UnlinkGuard(reply_path.clone());

    // Open reply FIFO read-only non-blocking BEFORE sending request so the
    // daemon's O_WRONLY | O_NONBLOCK open succeeds immediately.
    let reply_file = open_fifo(&reply_path, libc::O_RDONLY | libc::O_NONBLOCK)?;

    let mut payload = request.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "reply".to_owned(),
            serde_json::Value::String(reply_name.clone()),
        );
    }
    let mut line = payload.to_string();
    line.push('\n');

    {
        let mut req_file = open_fifo_wronly_nonblock(&runtime_dir.join("rpc.fifo"))?;
        req_file.write_all(line.as_bytes())?;
    }

    let deadline = Instant::now() + wait;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];
    let fd = reply_file.as_raw_fd();
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(pos + 1);
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for rpc.fifo reply",
            ));
        }
        let remain_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid single-element pollfd struct.
        let ready = unsafe { libc::poll(&mut pfd, 1, remain_ms.max(1)) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if ready == 0 {
            continue;
        }
        // SAFETY: `chunk` is a valid writable buffer of `chunk.len()` bytes.
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n > 0 {
            buf.extend_from_slice(&chunk[..n as usize]);
        } else if n == 0 {
            if !buf.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    let response =
        String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if response.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty rpc.fifo response",
        ));
    }
    Ok(response)
}

fn rpc_on_stream(mut stream: UnixStream, request_line: &str) -> io::Result<String> {
    stream.write_all(request_line.as_bytes())?;
    if !request_line.ends_with('\n') {
        stream.write_all(b"\n")?;
    }
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response)?;
    if response.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty rpc response",
        ));
    }
    Ok(response)
}

pub(crate) fn parse_status_line(line: &str) -> io::Result<TelemetrySnapshot> {
    serde_json::from_str::<TelemetrySnapshot>(line)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
pub(crate) fn status_request() -> &'static str {
    "{\"op\":\"status\"}\n"
}

#[cfg(test)]
pub(crate) fn set_gate_request(limit: usize) -> String {
    serde_json::json!({ "op": "set_gate", "limit": limit }).to_string()
}

#[cfg(test)]
pub(crate) fn set_debug_request(session_id: &str, enabled: bool) -> String {
    serde_json::json!({
        "op": "set_debug",
        "session_id": session_id,
        "enabled": enabled,
    })
    .to_string()
}

#[cfg(test)]
pub(crate) fn reset_stats_request() -> &'static str {
    "{\"op\":\"reset_stats\"}\n"
}

pub(crate) fn fetch_status(runtime_dir: &Path) -> io::Result<TelemetrySnapshot> {
    let line = rpc_roundtrip(runtime_dir, &serde_json::json!({ "op": "status" }))?;
    parse_status_line(&line)
}

pub(crate) fn set_gate(runtime_dir: &Path, limit: usize) -> io::Result<()> {
    let _ = rpc_roundtrip(
        runtime_dir,
        &serde_json::json!({ "op": "set_gate", "limit": limit }),
    )?;
    Ok(())
}

pub(crate) fn set_debug(runtime_dir: &Path, session_id: &str, enabled: bool) -> io::Result<()> {
    let _ = rpc_roundtrip(
        runtime_dir,
        &serde_json::json!({
            "op": "set_debug",
            "session_id": session_id,
            "enabled": enabled,
        }),
    )?;
    Ok(())
}

pub(crate) fn reset_stats(runtime_dir: &Path) -> io::Result<()> {
    let _ = rpc_roundtrip(runtime_dir, &serde_json::json!({ "op": "reset_stats" }))?;
    Ok(())
}

/// Ensures `rush --daemon --dir <runtime_dir>` is running. Non-fatal if the
/// installed `rush` binary does not yet support `--daemon` or fails to spawn.
pub(crate) fn ensure_daemon(runtime_dir: &Path, rush_program: &Path) {
    let sock = runtime_dir.join("rpc.sock");
    let fifo = runtime_dir.join("rpc.fifo");
    if UnixStream::connect(&sock).is_ok() || open_fifo_wronly_nonblock(&fifo).is_ok() {
        return;
    }
    let mut command = Command::new(rush_program);
    command
        .arg("--daemon")
        .arg("--dir")
        .arg(runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::open_files::restore(&mut command);
    match command.spawn() {
        // Wait for it on a thread of its own, so that it leaves no zombie.
        Ok(mut child) => {
            #[cfg(test)]
            repair_tests::note_start(runtime_dir, &command);
            let _ = thread::Builder::new()
                .name("rusterm-rush-reap".to_owned())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(err) => eprintln!("{CLI}: cannot start rush --daemon: {err}"),
    }
}

struct PollSignal {
    stop: bool,
    poke: u64,
}

/// Live bridge between `rusterm` and `rush --daemon`.
pub(crate) struct RushBridge {
    dirs: RushDirs,
    /// The `rush` of the newest tab. The lock also keeps a spawn and the
    /// poller from repairing at the same time.
    rush_program: Arc<Mutex<PathBuf>>,
    /// Held while the supervisor may be handing one daemon over to the next, and
    /// `true` while that goes on with the next poll. Nobody waits for it.
    daemon: Arc<Mutex<bool>>,
    panel_open: Arc<AtomicBool>,
    signal: Arc<(Mutex<PollSignal>, Condvar)>,
    poller: Option<JoinHandle<()>>,
}

impl RushBridge {
    #[cfg(test)]
    pub(crate) fn start(
        rush_program: PathBuf,
        runtime_dir: PathBuf,
        on_update: impl Fn(TelemetrySnapshot) + Send + 'static,
    ) -> io::Result<Self> {
        Self::start_with(
            rush_program,
            RushDirs::under(runtime_dir),
            REPAIR_INTERVAL,
            on_update,
        )
    }

    /// Starts the bridge even when the shims cannot be made yet: the poller
    /// and each later spawn try again.
    pub(crate) fn start_with(
        rush_program: PathBuf,
        dirs: RushDirs,
        repair_interval: Duration,
        on_update: impl Fn(TelemetrySnapshot) + Send + 'static,
    ) -> io::Result<Self> {
        // Fail before a test can replace live shims or send RPCs to the user's daemon.
        #[cfg(test)]
        if let Some(home) = std::env::var_os("HOME") {
            assert_ne!(
                dirs,
                RushDirs::for_home(Path::new(&home)),
                "use a private Rush runtime in tests"
            );
        }
        let daemon = Arc::new(Mutex::new(false));
        if let Err(err) = repair(&dirs, &rush_program, &daemon) {
            eprintln!("{CLI}: rush shims unavailable: {err}");
        }
        let rush_program = Arc::new(Mutex::new(rush_program));
        let panel_open = Arc::new(AtomicBool::new(false));
        let signal = Arc::new((
            Mutex::new(PollSignal {
                stop: false,
                poke: 0,
            }),
            Condvar::new(),
        ));
        let poll_dirs = dirs.clone();
        let problem = dirs.problem.clone();
        let daemon_dir = dirs.daemon.clone();
        let poll_rush = Arc::clone(&rush_program);
        let poll_daemon = Arc::clone(&daemon);
        let check_daemon = Arc::clone(&daemon);
        let poll_panel = Arc::clone(&panel_open);
        let poll_signal = Arc::clone(&signal);
        let poller = thread::Builder::new()
            .name("rusterm-rush-telemetry".to_owned())
            .spawn(move || {
                let mut last_error = None;
                let mut supervisor = supervisor::Supervisor::default();
                let sync_dir = daemon_dir.clone();
                let sync = |mut snap: TelemetrySnapshot| {
                    let program = poll_rush
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    // Only a daemon that answers is ever handed over.
                    let mut handover = (snap.ok || supervisor.hands_over())
                        .then(|| poll_daemon.lock().unwrap_or_else(PoisonError::into_inner));
                    snap.sync_state = supervisor.tick(&sync_dir, &program, &snap);
                    if snap.sync_state == "Synced"
                        && snap.build["build_id"] != supervisor.active_id.as_str()
                    {
                        if let Ok(fresh) = fetch_status(&sync_dir) {
                            snap = fresh;
                            snap.sync_state = supervisor.tick(&sync_dir, &program, &snap);
                        }
                    }
                    if let Some(goes_on) = &mut handover {
                        **goes_on = supervisor.hands_over();
                    }
                    if let Some(problem) = &problem {
                        snap.sync_state.clone_from(problem);
                    }
                    snap
                };
                let check = || {
                    let rush = poll_rush.lock().unwrap_or_else(PoisonError::into_inner);
                    let error = repair(&poll_dirs, &rush, &check_daemon)
                        .err()
                        .map(|err| err.to_string());
                    // Say it once, not at every check.
                    if error != last_error {
                        if let Some(error) = &error {
                            eprintln!("{CLI}: rush shims unavailable: {error}");
                        }
                        last_error = error;
                    }
                };
                poll_loop(
                    &daemon_dir,
                    sync,
                    check,
                    repair_interval,
                    &poll_panel,
                    &poll_signal,
                    on_update,
                );
            })?;
        Ok(Self {
            dirs,
            rush_program,
            daemon,
            panel_open,
            signal,
            poller: Some(poller),
        })
    }

    /// Checks the shims and the daemon, then points the tab at them. When the
    /// shims cannot be made, the tab gets none of their settings and the
    /// reason is returned.
    pub(crate) fn prepare_session(
        &self,
        rush_program: &Path,
        session_id: SessionId,
        options: &mut SpawnOptions,
    ) -> io::Result<()> {
        let repaired = {
            let mut current = self
                .rush_program
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let repaired = repair(&self.dirs, rush_program, &self.daemon);
            if repaired.is_ok() {
                *current = rush_program.to_path_buf();
            }
            repaired
        };
        if let Err(err) = repaired {
            fallback_env(options, &self.dirs, |name| std::env::var_os(name));
            return Err(err);
        }
        let inherited_path = std::env::var_os("PATH");
        let login_shell = std::env::var_os("SHELL");
        inject_env(
            options,
            session_id,
            &self.dirs.daemon,
            &self.dirs.shims(),
            rush_program,
            inherited_path.as_deref(),
            login_shell.as_deref(),
        );
        Ok(())
    }

    pub(crate) fn set_panel_open(&self, open: bool) {
        let prev = self.panel_open.swap(open, Ordering::SeqCst);
        if open && !prev {
            self.poke();
        }
    }

    pub(crate) fn set_gate(&self, limit: usize) {
        if set_gate(&self.dirs.daemon, limit).is_ok() {
            self.poke();
        }
    }

    pub(crate) fn set_debug(&self, session_id: &str, enabled: bool) {
        if set_debug(&self.dirs.daemon, session_id, enabled).is_ok() {
            self.poke();
        }
    }

    pub(crate) fn reset_stats(&self) {
        if reset_stats(&self.dirs.daemon).is_ok() {
            self.poke();
        }
    }

    fn poke(&self) {
        let (lock, cv) = &*self.signal;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.poke = guard.poke.wrapping_add(1);
        cv.notify_all();
    }
}

impl Drop for RushBridge {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.signal;
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            guard.stop = true;
            cv.notify_all();
        }
        if let Some(handle) = self.poller.take() {
            let _ = handle.join();
        }
    }
}

/// Polls the daemon in `runtime_dir`. `sync` keeps it at the installed version
/// and `check` repairs the shims and the daemon at most every
/// `repair_interval`.
fn poll_loop(
    runtime_dir: &Path,
    mut sync: impl FnMut(TelemetrySnapshot) -> TelemetrySnapshot,
    mut check: impl FnMut(),
    repair_interval: Duration,
    panel_open: &AtomicBool,
    signal: &(Mutex<PollSignal>, Condvar),
    on_update: impl Fn(TelemetrySnapshot),
) {
    let mut last_full: Option<TelemetrySnapshot> = None;
    let mut last_summary: Option<VisibleSummary> = None;
    let mut last_poke = 0u64;
    let mut checked = Instant::now();
    loop {
        if checked.elapsed() >= repair_interval {
            check();
            checked = Instant::now();
        }
        let snap = sync(fetch_status(runtime_dir).unwrap_or_default());
        let open = panel_open.load(Ordering::SeqCst);
        let summary = VisibleSummary::of(&snap);
        let changed = if open {
            last_full.as_ref() != Some(&snap)
        } else {
            last_summary.as_ref() != Some(&summary)
        };
        if changed {
            last_full = Some(snap.clone());
            last_summary = Some(summary);
            on_update(snap);
        }
        let (lock, cv) = signal;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.stop {
            return;
        }
        if guard.poke != last_poke {
            last_poke = guard.poke;
            continue;
        }
        let (next, _) = cv
            .wait_timeout(guard, POLL_INTERVAL.min(repair_interval))
            .unwrap_or_else(PoisonError::into_inner);
        guard = next;
        if guard.stop {
            return;
        }
        last_poke = guard.poke;
    }
}

#[cfg(test)]
pub(crate) fn assert_test_shims(runtime: &Path, program: &Path) {
    for name in SHIM_NAMES {
        let link = runtime.join("shims").join(name);
        assert_eq!(fs::read_link(&link).unwrap(), program, "{name}");
    }
}

/// Each open panel owns its selected time range. No history RPCs while closed.
pub(crate) fn history_worker(
    runtime_dir: &Path,
    input: std::sync::mpsc::Receiver<Option<u64>>,
    output: impl Fn((u64, serde_json::Value)),
) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut selection = None;
    loop {
        selection = match selection {
            None => match input.recv() {
                Ok(v) => v,
                Err(_) => return,
            },
            Some(n) => match input.recv_timeout(Duration::from_secs(10)) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => Some(n),
                Err(_) => return,
            },
        };
        if let Some(n) = selection {
            let result = rpc_roundtrip(
                runtime_dir,
                &serde_json::json!({"op":"history","minutes":n}),
            )
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
            output((n, result));
        }
    }
}

#[cfg(test)]
mod repair_tests {
    use super::*;

    const NEVER: Duration = Duration::from_secs(3600);
    const SOON: Duration = Duration::from_millis(50);

    /// A folder of its own for one test, removed at the end. Never `/tmp`
    /// itself and never the real runtime folder.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("hg-rr-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A stub `rush` that ends, as a daemon that is gone again at once. When
        /// it gets to run is not known: macOS looks at a new program first.
        fn rush(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }

        fn dirs(&self) -> RushDirs {
            RushDirs::under(self.0.join("rt"))
        }

        /// The daemons that the app started: the program and its arguments.
        fn starts(&self) -> Vec<Vec<OsString>> {
            let daemon = self.dirs().daemon;
            let starts = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
            let mine = starts.iter().filter(|(dir, _)| *dir == daemon);
            mine.map(|(_, line)| line.clone()).collect()
        }

        /// What one start of the daemon `rush` looks like in [`Scratch::starts`].
        fn daemon_of(&self, rush: &Path) -> Vec<OsString> {
            let daemon = self.dirs().daemon;
            let line = [rush.as_ref(), "--daemon".as_ref(), "--dir".as_ref()];
            let line = line.into_iter().chain([daemon.as_os_str()]);
            line.map(OsStr::to_owned).collect()
        }
    }

    /// Every daemon that was started, by its folder. Noted when the start has
    /// succeeded, so a test need not wait until the program gets to run.
    static STARTS: Mutex<Vec<(PathBuf, Vec<OsString>)>> = Mutex::new(Vec::new());

    pub(super) fn note_start(runtime_dir: &Path, command: &Command) {
        let line = std::iter::once(command.get_program()).chain(command.get_args());
        STARTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((runtime_dir.to_owned(), line.map(OsStr::to_owned).collect()));
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bridge(rush: &Path, dirs: &RushDirs, interval: Duration) -> RushBridge {
        RushBridge::start_with(rush.to_path_buf(), dirs.clone(), interval, |_| {}).unwrap()
    }

    fn spawn_options(bridge: &RushBridge, rush: &Path) -> (io::Result<()>, SpawnOptions) {
        let mut options = SpawnOptions::new(rush, "/");
        let result = bridge.prepare_session(rush, 3, &mut options);
        (result, options)
    }

    fn shims_point_at(dirs: &RushDirs, rush: &Path) -> bool {
        SHIM_NAMES
            .iter()
            .all(|name| fs::read_link(dirs.shims().join(name)).is_ok_and(|target| target == rush))
    }

    fn eventually(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn has(options: &SpawnOptions, key: &str) -> bool {
        options.env.iter().any(|(k, _)| k == key)
    }

    #[test]
    fn cargo_test_programs_are_told_apart_from_the_app() {
        assert!(is_test_program(Path::new("/t/debug/deps/tabs-0a1b")));
        assert!(!is_test_program(Path::new("/t/debug/rusterm")));
        assert!(!is_test_program(Path::new(
            "/Applications/Rusterm.app/Contents/MacOS/rusterm"
        )));
        assert!(is_test_program(&std::env::current_exe().unwrap()));
    }

    #[test]
    fn each_test_has_a_runtime_folder_of_its_own() {
        let root = || default_dirs().unwrap().root;
        let here = root();
        let there = thread::spawn(root).join().unwrap();

        assert!(here.starts_with(std::env::temp_dir()));
        assert!(there.starts_with(std::env::temp_dir()));
        assert_ne!(here, there);
    }

    fn socket_length(dirs: &RushDirs) -> usize {
        dirs.daemon.join("rpc.sock").as_os_str().len()
    }

    #[test]
    fn programs_are_in_the_home_folder_and_data_is_in_application_support() {
        let dirs = RushDirs::for_home(Path::new("/Users/a"));

        let data = Path::new("/Users/a/Library/Application Support/rusterm/rush");
        assert_eq!(dirs.root, Path::new("/Users/a/.rusterm/rush"));
        assert_eq!(dirs.daemon, data);
        assert_eq!(dirs.former.as_deref(), Some(data));
    }

    #[test]
    fn only_the_daemon_folder_moves_when_the_socket_path_is_too_long() {
        // `rpc.sock` below Application Support is 50 bytes longer than home.
        let fits = PathBuf::from(format!("/{}", "a".repeat(52)));
        let long = PathBuf::from(format!("/{}", "a".repeat(53)));

        assert_eq!(socket_length(&RushDirs::for_home(&fits)), 103);
        assert_eq!(
            RushDirs::for_home(&fits).daemon,
            fits.join("Library/Application Support/rusterm/rush")
        );
        let dirs = RushDirs::for_home(&long);
        assert_eq!(dirs.root, long.join(".rusterm/rush"));
        assert_eq!(dirs.daemon, dirs.root);
        assert!(socket_length(&dirs) <= 103);
    }

    #[test]
    fn a_home_too_long_for_any_socket_keeps_the_daemon_folder() {
        // rush still has `rpc.fifo` there.
        let home = PathBuf::from(format!("/{}", "a".repeat(100)));

        let dirs = RushDirs::for_home(&home);

        assert_eq!(Some(dirs.daemon), dirs.former);
    }

    #[test]
    fn a_new_tab_gets_no_path_below_tmp() {
        let dirs = RushDirs::for_home(Path::new("/Users/a"));
        let mut options = SpawnOptions::new("rush", "/");

        inject_env(
            &mut options,
            1,
            &dirs.daemon,
            &dirs.shims(),
            Path::new("/Users/a/.local/bin/rush"),
            None,
            None,
        );

        for key in [
            "CLAUDE_CODE_SHELL_PREFIX",
            "RUSH_SHIM_DIR",
            "RUSH_DAEMON_DIR",
            "PATH",
        ] {
            let (_, value) = options.env.iter().find(|(k, _)| k == key).unwrap();
            assert!(Path::new(value).starts_with("/Users/a"), "{key}: {value:?}");
        }
    }

    #[test]
    fn the_next_spawn_creates_deleted_shims_again() {
        let scratch = Scratch::new("respawn");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let bridge = bridge(&rush, &dirs, NEVER);
        spawn_options(&bridge, &rush).0.unwrap();
        fs::remove_dir_all(&dirs.root).unwrap();

        spawn_options(&bridge, &rush).0.unwrap();

        assert!(shims_point_at(&dirs, &rush));
    }

    #[test]
    fn running_tabs_get_deleted_shims_back_without_a_spawn() {
        let scratch = Scratch::new("periodic");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let _bridge = bridge(&rush, &dirs, SOON);
        // In one step: the bridge puts the links back while they are removed one
        // after the other, and the folder is then not empty.
        fs::rename(&dirs.root, scratch.0.join("gone")).unwrap();

        eventually("shims never came back", || shims_point_at(&dirs, &rush));
    }

    #[test]
    fn a_shim_of_another_binary_is_replaced_at_the_next_spawn() {
        let scratch = Scratch::new("moved");
        let (old, new) = (scratch.rush("rush-old"), scratch.rush("rush-new"));
        let dirs = scratch.dirs();
        let bridge = bridge(&old, &dirs, NEVER);

        spawn_options(&bridge, &new).0.unwrap();

        assert!(shims_point_at(&dirs, &new));
    }

    #[test]
    fn a_spawn_starts_a_daemon_that_is_gone() {
        let scratch = Scratch::new("daemon-spawn");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let bridge = bridge(&rush, &dirs, NEVER);
        assert_eq!(scratch.starts(), [scratch.daemon_of(&rush)]);

        spawn_options(&bridge, &rush).0.unwrap();

        assert_eq!(scratch.starts(), vec![scratch.daemon_of(&rush); 2]);
    }

    #[test]
    fn a_daemon_that_is_gone_is_started_again_while_tabs_run() {
        let scratch = Scratch::new("daemon-poll");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let _bridge = bridge(&rush, &dirs, SOON);

        eventually("daemon not started again", || scratch.starts().len() >= 3);
        assert_eq!(scratch.starts().last(), Some(&scratch.daemon_of(&rush)));
    }

    #[test]
    fn a_spawn_leaves_the_daemon_to_a_supervisor_that_holds_it() {
        let scratch = Scratch::new("handoff");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let bridge = bridge(&rush, &dirs, NEVER);
        assert_eq!(scratch.starts().len(), 1);
        fs::remove_dir_all(dirs.shims()).unwrap();

        let held = bridge.daemon.lock().unwrap();
        spawn_options(&bridge, &rush).0.unwrap();

        assert!(shims_point_at(&dirs, &rush), "the shims are still repaired");
        assert_eq!(scratch.starts().len(), 1, "no daemon during a handover");
        drop(held);
    }

    #[test]
    fn a_tab_starts_without_the_prefix_when_shims_cannot_be_made() {
        let scratch = Scratch::new("blocked");
        let rush = scratch.rush("rush");
        // A file where the parent folder should be.
        fs::write(scratch.0.join("file"), "").unwrap();
        let dirs = RushDirs::under(scratch.0.join("file/rt"));
        let bridge = bridge(&rush, &dirs, NEVER);

        let (result, options) = spawn_options(&bridge, &rush);

        assert!(result.is_err(), "the reason is returned to be logged");
        for key in [
            "CLAUDE_CODE_SHELL_PREFIX",
            "RUSH_SHIM_DIR",
            "RUSH_DAEMON_DIR",
        ] {
            assert!(!has(&options, key), "{key}");
        }
        // Set only to take inherited shim folders out, when there are any.
        for (_, path) in options.env.iter().filter(|(k, _)| k == "PATH") {
            assert!(
                std::env::split_paths(path).all(|entry| !is_rusterm_shims(&entry, &dirs.shims()))
            );
        }
    }

    #[test]
    fn the_poller_makes_the_shims_once_the_folder_can_be_made() {
        let scratch = Scratch::new("unblocked");
        let rush = scratch.rush("rush");
        fs::write(scratch.0.join("file"), "").unwrap();
        let dirs = RushDirs::under(scratch.0.join("file/rt"));
        let _bridge = bridge(&rush, &dirs, SOON);
        // Long enough for checks that fail.
        thread::sleep(SOON * 3);

        fs::remove_file(scratch.0.join("file")).unwrap();

        eventually("shims never came", || shims_point_at(&dirs, &rush));
    }

    #[test]
    fn shims_of_a_missing_rush_are_not_injected() {
        let scratch = Scratch::new("no-rush");
        let (rush, dirs) = (scratch.rush("rush"), scratch.dirs());
        let bridge = bridge(&rush, &dirs, NEVER);

        let (result, options) = spawn_options(&bridge, &scratch.0.join("rush-gone"));

        assert!(result.is_err());
        assert!(!has(&options, "CLAUDE_CODE_SHELL_PREFIX"));
    }

    #[test]
    fn a_fallback_tab_drops_inherited_rusterm_shim_settings() {
        let dirs = RushDirs::under("/rt");
        let mut options = SpawnOptions::new("rush", "/");

        fallback_env(&mut options, &dirs, |name| match name {
            "CLAUDE_CODE_SHELL_PREFIX" => Some("/rt/shims/rush-agent".into()),
            "RUSH_SHIM_DIR" => Some("/rt/shims".into()),
            "RUSH_DAEMON_DIR" => Some("/rt".into()),
            "PATH" => Some("/rt/shims:/tmp/hangar-rush-501/shims:/usr/bin".into()),
            _ => None,
        });

        assert_eq!(
            options.env_remove,
            [
                "CLAUDE_CODE_SHELL_PREFIX",
                "RUSH_SHIM_DIR",
                "RUSH_DAEMON_DIR"
            ]
        );
        assert_eq!(options.env, [("PATH".into(), "/usr/bin".into())]);
    }

    #[test]
    fn a_fallback_tab_keeps_the_users_own_prefix() {
        let mut options = SpawnOptions::new("rush", "/");

        fallback_env(&mut options, &RushDirs::under("/rt"), |name| match name {
            "CLAUDE_CODE_SHELL_PREFIX" => Some("/usr/local/bin/wrap".into()),
            "PATH" => Some("/usr/bin".into()),
            _ => None,
        });

        assert!(options.env_remove.is_empty());
        assert!(options.env.is_empty());
    }

    /// Every folder that a tab of the old app has in its `PATH` (docs/rename.md, 2.5).
    const OLD_TAB_PATH: &str = "/Users/a/Library/Application Support/hangar/rush/shims:\
        /Users/a/Library/Application Support/hangar-preview/rush/shims:\
        /Users/a/.hangar/rush/shims:/Users/a/.hangar-preview/rush/shims:\
        /tmp/hangar-rush-501/shims:/Users/a/.hangar/profiles/3f2a/bin:\
        /Users/a/.hangar/preview-bin:/Users/a/hangar/bin:/usr/bin";

    #[test]
    fn a_tab_opened_from_an_old_tab_has_the_whole_new_set_and_no_old_folder() {
        let mut options = SpawnOptions::new("rush", "/");
        inject_env(
            &mut options,
            7,
            Path::new("/rt"),
            Path::new("/rt/shims"),
            Path::new("/usr/bin/rush"),
            Some(OsStr::new(OLD_TAB_PATH)),
            None,
        );
        let path = options.env.iter().find(|(k, _)| k == "PATH").unwrap();
        // A folder that only has the word in its name is of the user.
        assert_eq!(path.1, "/rt/shims:/Users/a/hangar/bin:/usr/bin");
        for (name, value) in &options.env {
            assert!(!name.to_string_lossy().starts_with("HANGAR_"), "{name:?}");
            let text = value.to_string_lossy();
            assert!(!text.contains("Support/hangar"), "{name:?}: {text}");
        }
        for name in ["RUSTERM_SESSION_ID", "RUSTERM_AGENT_BRIEF"] {
            assert!(has(&options, name), "{name}");
        }
    }

    #[test]
    fn a_start_from_an_old_tab_forgets_the_rush_of_the_old_app() {
        for old in [
            "/Users/a/Library/Application Support/hangar/rush",
            "/Users/a/Library/Application Support/hangar-preview/rush",
            "/Users/a/.hangar/rush",
            "/tmp/hangar-rush-501",
        ] {
            let changes = without_old_tab(|name| match name {
                "CLAUDE_CODE_SHELL_PREFIX" => Some(format!("{old}/shims/rush-agent").into()),
                "RUSH_SHIM_DIR" => Some(format!("{old}/shims").into()),
                "RUSH_DAEMON_DIR" => Some(old.into()),
                "PATH" => Some(OLD_TAB_PATH.into()),
                _ => None,
            });
            assert_eq!(
                changes,
                [
                    ("RUSH_SHIM_DIR", None),
                    ("RUSH_DAEMON_DIR", None),
                    ("CLAUDE_CODE_SHELL_PREFIX", None),
                    ("PATH", Some("/Users/a/hangar/bin:/usr/bin".into())),
                ],
                "{old}"
            );
        }
    }

    #[test]
    fn a_start_keeps_the_settings_of_the_user_and_of_this_app() {
        for own in [
            "/Users/a/work/hangar/rush",
            "/Users/a/Library/Application Support/rusterm/rush",
        ] {
            let changes = without_old_tab(|name| match name {
                "CLAUDE_CODE_SHELL_PREFIX" => Some(format!("{own}/shims/rush-agent").into()),
                "RUSH_SHIM_DIR" => Some(format!("{own}/shims").into()),
                "RUSH_DAEMON_DIR" => Some(own.into()),
                "PATH" => Some(format!("{own}/shims:/usr/bin").into()),
                _ => None,
            });
            assert!(changes.is_empty(), "{own}: {changes:?}");
        }
        assert!(without_old_tab(|_| None).is_empty());
    }

    #[test]
    fn a_fallback_tab_opened_from_an_old_tab_drops_the_old_settings() {
        for old in [
            "/Users/a/Library/Application Support/hangar/rush",
            "/Users/a/Library/Application Support/hangar-preview/rush",
            "/Users/a/.hangar/rush",
        ] {
            let mut options = SpawnOptions::new("rush", "/");
            fallback_env(&mut options, &RushDirs::under("/rt"), |name| match name {
                "CLAUDE_CODE_SHELL_PREFIX" => Some(format!("{old}/shims/rush-agent").into()),
                "RUSH_SHIM_DIR" => Some(format!("{old}/shims").into()),
                "RUSH_DAEMON_DIR" => Some(old.into()),
                "PATH" => Some(OLD_TAB_PATH.into()),
                _ => None,
            });
            assert_eq!(
                options.env_remove,
                [
                    "CLAUDE_CODE_SHELL_PREFIX",
                    "RUSH_SHIM_DIR",
                    "RUSH_DAEMON_DIR"
                ],
                "{old}"
            );
            assert_eq!(
                options.env,
                [("PATH".into(), "/Users/a/hangar/bin:/usr/bin".into())]
            );
        }
    }

    #[test]
    fn a_new_tab_does_not_inherit_the_old_tmp_shims_in_path() {
        let mut options = SpawnOptions::new("rush", "/");

        inject_env(
            &mut options,
            1,
            Path::new("/rt"),
            Path::new("/rt/shims"),
            Path::new("/usr/bin/rush"),
            Some(OsStr::new("/tmp/hangar-rush-501/shims:/usr/bin")),
            None,
        );

        let path = options.env.iter().find(|(k, _)| k == "PATH").unwrap();
        assert_eq!(path.1, "/rt/shims:/usr/bin");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_channel_has_its_own_rush_daemon() {
        for home in [
            "/Users/someone",
            "/Users/a-rather-long-account-name-for-a-socket-path",
        ] {
            let stable = RushDirs::for_channel(Path::new(home), "rusterm");
            let preview = RushDirs::for_channel(Path::new(home), "rusterm-preview");
            assert_ne!(stable.daemon, preview.daemon, "{home}");
            assert_ne!(stable.shims(), preview.shims(), "{home}");
            // The stable folders stay where they were.
            assert_eq!(stable, RushDirs::for_home(Path::new(home)));
        }
    }
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/rusterm-rb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn history_uses_session_runtime() {
        use std::os::unix::net::UnixListener;
        let runtime = scratch("history");
        let server = UnixListener::bind(runtime.join("rpc.sock")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (send, results) = std::sync::mpsc::channel();
        let dir = runtime.clone();
        let worker = thread::spawn(move || history_worker(&dir, rx, |v| send.send(v).unwrap()));
        tx.send(Some(30)).unwrap();
        server.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut socket = loop {
            if let Ok((s, _)) = server.accept() {
                break s;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        let mut request = String::new();
        BufReader::new(&socket).read_line(&mut request).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&request).unwrap(),
            serde_json::json!({"op":"history","minutes":30})
        );
        writeln!(socket, "{}", serde_json::json!({"fixture":true})).unwrap();
        assert_eq!(
            results.recv_timeout(Duration::from_secs(2)).unwrap(),
            (30, serde_json::json!({"fixture":true}))
        );
        drop(tx);
        worker.join().unwrap();
        fs::remove_dir_all(runtime).unwrap();
    }
    #[test]
    fn setup_shims_creates_0700_dirs_and_all_five_symlinks() {
        let dir = scratch("shims");
        let runtime = dir.join("runtime");
        let rush = dir.join("rush");
        std::fs::write(&rush, "#!/bin/sh\n").unwrap();

        let shims = setup_shims(&runtime, &rush).unwrap();
        assert_eq!(shims, runtime.join("shims"));
        assert_eq!(
            std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // `rush` in a tab is the program of the tab (docs/bundled-rush.md).
        for name in ["rush-agent", "rush", "sh", "bash", "zsh"] {
            let link = shims.join(name);
            assert_eq!(std::fs::read_link(&link).unwrap(), rush, "{name}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_shim_never_points_at_the_shim_folder_itself() {
        let dir = scratch("shims-loop");
        let runtime = dir.join("runtime");
        let shims = setup_shims(&runtime, Path::new("/bin/sh")).unwrap();
        // A rush found on the PATH of a tab would be the shim `rush` itself.
        let error = setup_shims(&runtime, &shims.join("rush")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_link(shims.join("rush")).unwrap(),
            Path::new("/bin/sh")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn inject_env_sets_all_frozen_contract_v1_variables() {
        let mut opts = SpawnOptions::new("/usr/local/bin/rush", "/tmp");
        inject_env(
            &mut opts,
            42,
            Path::new("/tmp/rusterm-rush-501"),
            Path::new("/tmp/rusterm-rush-501/shims"),
            Path::new("/usr/local/bin/rush"),
            Some(OsStr::new("/usr/bin:/bin")),
            Some(OsStr::new("/bin/zsh")),
        );
        let get = |k: &str| {
            opts.env
                .iter()
                .rev()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("RUSTERM_SESSION_ID").as_deref(), Some("42"));
        let brief = get("RUSTERM_AGENT_BRIEF").expect("Rusterm provides the startup prompt");
        assert_eq!(brief, include_str!("../docs/agent-context.md"));
        assert!(!brief.contains("--when-idle"));
        assert!(!brief.contains("tab wait"));
        assert!(!brief.contains("/tmp/rusterm-rush-501"));
        assert_eq!(
            get("RUSH_DAEMON_DIR").as_deref(),
            Some("/tmp/rusterm-rush-501")
        );
        assert_eq!(
            get("CLAUDE_CODE_SHELL_PREFIX").as_deref(),
            Some("/tmp/rusterm-rush-501/shims/rush-agent")
        );
        assert_eq!(get("RUSH_LOGIN_SHELL").as_deref(), Some("/bin/zsh"));
        assert_eq!(get("SHELL").as_deref(), Some("/usr/local/bin/rush"));
        assert_eq!(
            get("RUSH_SHIM_DIR").as_deref(),
            Some("/tmp/rusterm-rush-501/shims")
        );
        assert_eq!(
            get("PATH").as_deref(),
            Some("/tmp/rusterm-rush-501/shims:/usr/bin:/bin")
        );
    }

    #[test]
    fn rpc_client_parses_status_and_sends_control_ops() {
        let roundtrip = |req: &str, resp: &str| -> (String, String) {
            let (client, server) = UnixStream::pair().unwrap();
            let resp = resp.to_owned();
            let handle = std::thread::spawn(move || {
                let mut reader = BufReader::new(server.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut writer = server;
                writeln!(writer, "{resp}").unwrap();
                line.trim().to_owned()
            });
            let got = rpc_on_stream(client, req).unwrap();
            let sent = handle.join().unwrap();
            (sent, got)
        };

        let status_json = r#"{"ok":true,"daemon_pid":1234,"uptime_secs":99,"total_calls":100,"rush_inproc_calls":80,"rush_daemon_calls":10,"rush_ext_calls":7,"fallback_zsh_calls":2,"fallback_bash_calls":1,"fallback_sh_calls":0,"blocked_calls":0,"m1_no_shell_pct":97.0,"m2_inproc_pct":90.0,"total_cpu_us":50000,"total_wall_us":90000,"estimated_saved_cpu_us":4500000,"gate_limit":6,"gate_active":2,"gate_queued":1,"total_gate_wait_us":12000,"sessions":[{"id":"0","active_cmds":3,"total_calls":50,"debug_trace":true}],"top_forms":[{"form":"grep -rn | head -n","count":40,"route":"rush_inproc","total_cpu_us":1200,"total_wall_us":2000,"max_wall_us":150}],"top_fallbacks":[{"reason":"zsh glob qualifier","count":2}]}"#;
        let (sent, got) = roundtrip(status_request(), status_json);
        assert_eq!(sent, "{\"op\":\"status\"}");
        let snap = parse_status_line(&got).unwrap();
        assert!(snap.ok);
        assert_eq!(snap.daemon_pid, 1234);
        assert_eq!(snap.total_calls, 100);
        assert_eq!(snap.gate_limit, 6);
        assert_eq!(snap.gate_active, 2);
        assert_eq!(snap.gate_queued, 1);
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].active_cmds, 3);
        assert!(snap.sessions[0].debug_trace);
        assert_eq!(snap.top_forms[0].form, "grep -rn | head -n");
        assert_eq!(snap.top_fallbacks[0].reason, "zsh glob qualifier");

        let (sent_gate, _) = roundtrip(&set_gate_request(8), "{\"ok\":true}");
        assert!(sent_gate.contains("\"set_gate\"") && sent_gate.contains("8"));
        let (sent_dbg, _) = roundtrip(&set_debug_request("0", false), "{\"ok\":true}");
        assert!(sent_dbg.contains("\"set_debug\"") && sent_dbg.contains("\"0\""));
        let (sent_rst, _) = roundtrip(reset_stats_request(), "{\"ok\":true}");
        assert_eq!(sent_rst, "{\"op\":\"reset_stats\"}");
    }

    #[test]
    fn is_rush_program_distinguishes_rush_from_system_shells() {
        assert!(is_rush_program(Path::new("/Users/me/.local/bin/rush")));
        assert!(is_rush_program(Path::new("/tmp/target/release/rush")));
        assert!(is_rush_program(Path::new("/tmp/rush-dev")));
        assert!(!is_rush_program(Path::new("/bin/sh")));
        assert!(!is_rush_program(Path::new("/bin/zsh")));
    }

    #[test]
    fn fifo_fallback_roundtrip_handles_status_and_control_ops_live() {
        let dir = scratch("fifo-rpc");
        let rpc_fifo = dir.join("rpc.fifo");
        mkfifo_0600(&rpc_fifo).unwrap();
        // Open the server end before spawning so the FIFO reader is live
        // before the client opens `rpc.fifo` with `O_WRONLY | O_NONBLOCK`.
        let file = open_fifo_rdwr(&rpc_fifo).unwrap();

        let dir_srv = dir.clone();
        let server = std::thread::spawn(move || {
            let mut reader = BufReader::new(file.try_clone().unwrap());
            let mut seen = Vec::new();
            for _ in 0..4 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let reply_name = req["reply"].as_str().unwrap().to_owned();
                assert!(!reply_name.contains('/') && !reply_name.contains(".."));
                let op = req["op"].as_str().unwrap().to_owned();
                seen.push(op.clone());
                let resp = if op == "status" {
                    r#"{"ok":true,"daemon_pid":777,"uptime_secs":12,"total_calls":50,"rush_inproc_calls":45,"rush_daemon_calls":3,"rush_ext_calls":2,"fallback_zsh_calls":0,"fallback_bash_calls":0,"fallback_sh_calls":0,"blocked_calls":0,"m1_no_shell_pct":100.0,"m2_inproc_pct":96.0,"total_cpu_us":1000,"total_wall_us":2000,"estimated_saved_cpu_us":50000,"gate_limit":4,"gate_active":1,"gate_queued":0,"total_gate_wait_us":0,"sessions":[{"id":"0","active_cmds":1,"total_calls":50,"debug_trace":true}],"top_forms":[],"top_fallbacks":[]}"#
                } else {
                    r#"{"ok":true}"#
                };
                let mut reply_file = open_fifo_wronly_nonblock(&dir_srv.join(&reply_name)).unwrap();
                writeln!(reply_file, "{resp}").unwrap();
            }
            drop(file);
            seen
        });

        // No rpc.sock exists, so rpc calls must automatically fall back to rpc.fifo.
        let snap = fetch_status(&dir).unwrap();
        assert!(snap.ok);
        assert_eq!(snap.daemon_pid, 777);
        assert_eq!(snap.gate_limit, 4);
        assert_eq!(snap.sessions[0].active_cmds, 1);

        set_gate(&dir, 8).unwrap();
        set_debug(&dir, "0", false).unwrap();
        reset_stats(&dir).unwrap();

        let ops = server.join().unwrap();
        assert_eq!(ops, ["status", "set_gate", "set_debug", "reset_stats"]);
        // Verify all temporary reply-*.fifo files were cleaned up.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("reply-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover reply fifos: {leftovers:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn uds_rpc_server_and_rush_bridge_lifecycle_and_helpers() {
        use std::os::unix::net::UnixListener;

        let dir = PathBuf::from(format!("/tmp/hg-rush-cov-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. TelemetrySnapshot helper methods + default_dirs + parse_status_line error.
        let mut snap = TelemetrySnapshot::default();
        snap.sessions.push(SessionTelemetry {
            id: "7".into(),
            active_cmds: 3,
            total_calls: 10,
            debug_trace: true,
        });
        assert_eq!(snap.active_cmds_for("7"), 3);
        assert_eq!(snap.active_cmds_for("999"), 0);
        assert!(snap.debug_trace_for("7"));
        assert!(!snap.debug_trace_for("999"));
        assert!(default_dirs()
            .unwrap()
            .root
            .starts_with(std::env::temp_dir()));
        assert!(parse_status_line("not-json").is_err());
        assert!(path_cstring(Path::new("/tmp/a\0b")).is_err());

        // 2. setup_shims replaces stale symlink & regular file; inject_env avoids duplicate PATH.
        let shims = dir.join("shims");
        fs::create_dir_all(&shims).unwrap();
        symlink(Path::new("/old/rush"), shims.join("sh")).unwrap();
        fs::write(shims.join("bash"), "regular").unwrap();
        let shims_dir = setup_shims(&dir, Path::new("/bin/sh")).unwrap();
        assert_eq!(
            fs::read_link(shims_dir.join("sh")).unwrap(),
            Path::new("/bin/sh")
        );
        assert_eq!(
            fs::read_link(shims_dir.join("bash")).unwrap(),
            Path::new("/bin/sh")
        );
        // Second call hits the already-matching symlink fast path.
        setup_shims(&dir, Path::new("/bin/sh")).unwrap();

        let mut opts = SpawnOptions::new("/bin/sh", "/");
        let prefixed = OsString::from(format!("{}:/usr/bin", shims_dir.display()));
        inject_env(
            &mut opts,
            2,
            &dir,
            &shims_dir,
            Path::new("/bin/sh"),
            Some(&prefixed),
            None,
        );
        let path_val = opts
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .unwrap()
            .1
            .to_string_lossy()
            .into_owned();
        assert_eq!(path_val, prefixed.to_string_lossy());
        let login_val = opts
            .env
            .iter()
            .find(|(k, _)| k == "RUSH_LOGIN_SHELL")
            .unwrap()
            .1
            .to_string_lossy()
            .into_owned();
        assert_eq!(login_val, "/bin/zsh");

        // 3. rpc_on_stream empty EOF error.
        let (c_eof, s_eof) = UnixStream::pair().unwrap();
        let _ = s_eof.shutdown(std::net::Shutdown::Both);
        drop(s_eof);
        assert!(rpc_on_stream(c_eof, "{\"op\":\"status\"}").is_err());

        // 4. Live mock UDS `rpc.sock` server driving `RushBridge::start`, `poll_loop`,
        //    `set_panel_open`, `set_gate`, `set_debug`, `reset_stats`, `inject_session_env`,
        //    and clean `Drop`.
        let sock_path = dir.join("rpc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_bg = Arc::clone(&stop_srv);
        let seen_ops: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_ops_bg = Arc::clone(&seen_ops);
        let gate_val = Arc::new(AtomicU64::new(4));
        let gate_val_bg = Arc::clone(&gate_val);

        let srv = thread::spawn(move || {
            while !stop_srv_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut line = String::new();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        if reader.read_line(&mut line).unwrap_or(0) > 0 {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                                let op = v["op"].as_str().unwrap_or("").to_owned();
                                seen_ops_bg.lock().unwrap().push(op.clone());
                                if op == "set_gate" {
                                    if let Some(lim) = v["limit"].as_u64() {
                                        gate_val_bg.store(lim, Ordering::Relaxed);
                                    }
                                }
                                let g = gate_val_bg.load(Ordering::Relaxed);
                                let resp = if op == "status" {
                                    format!(
                                        r#"{{"ok":true,"daemon_pid":55,"uptime_secs":3,"total_calls":10,"m1_no_shell_pct":95.0,"gate_limit":{g},"gate_active":1,"gate_queued":0,"sessions":[{{"id":"0","active_cmds":1,"total_calls":10,"debug_trace":false}}]}}"#
                                    )
                                } else {
                                    r#"{"ok":true}"#.to_owned()
                                };
                                let _ = writeln!(stream, "{resp}");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let updates: Arc<Mutex<Vec<TelemetrySnapshot>>> = Arc::new(Mutex::new(Vec::new()));
        let updates_bg = Arc::clone(&updates);
        let bridge = RushBridge::start(PathBuf::from("/bin/sh"), dir.clone(), move |snap| {
            updates_bg.lock().unwrap().push(snap);
        })
        .unwrap();

        let mut env_opts = SpawnOptions::new("/bin/sh", "/");
        bridge
            .prepare_session(Path::new("/bin/sh"), 0, &mut env_opts)
            .unwrap();
        assert!(env_opts.env.iter().any(|(k, _)| k == "RUSH_DAEMON_DIR"));

        let deadline = Instant::now() + Duration::from_secs(5);
        while updates.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < deadline,
                "initial telemetry update never arrived"
            );
            thread::sleep(Duration::from_millis(15));
        }

        bridge.set_panel_open(true);
        bridge.set_gate(8);
        bridge.set_debug("0", true);
        bridge.reset_stats();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !updates.lock().unwrap().iter().any(|u| u.gate_limit == 8) {
            assert!(
                Instant::now() < deadline,
                "updated gate_limit=8 never arrived"
            );
            thread::sleep(Duration::from_millis(15));
        }

        drop(bridge);
        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let ops = seen_ops.lock().unwrap().clone();
        assert!(ops.contains(&"status".to_owned()));
        assert!(ops.contains(&"set_gate".to_owned()));
        assert!(ops.contains(&"set_debug".to_owned()));
        assert!(ops.contains(&"reset_stats".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rpc_stream_and_fifo_edge_cases_and_ensure_daemon_spawn() {
        // `rpc_on_stream` returns UnexpectedEof when peer reads the request then closes cleanly.
        let (srv, cli) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let mut r = BufReader::new(srv);
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            let _ = r.get_ref().shutdown(std::net::Shutdown::Write);
        });
        let err = rpc_on_stream(cli, "{\"op\":\"status\"}").unwrap_err();
        peer.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // `inject_env` with already-prefixed shims_dir does not duplicate it,
        // and `None` inherited PATH uses shims_dir directly.
        let shims = PathBuf::from("/tmp/fake-shims");
        let mut opts1 = SpawnOptions::new("/bin/sh", "/");
        inject_env(
            &mut opts1,
            1,
            Path::new("/tmp/fake-rt"),
            &shims,
            Path::new("/usr/bin/rush"),
            Some(OsStr::new("/tmp/fake-shims:/usr/bin")),
            None,
        );
        let p1 = opts1
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .unwrap()
            .1
            .to_string_lossy()
            .into_owned();
        assert_eq!(p1, "/tmp/fake-shims:/usr/bin");

        let mut opts2 = SpawnOptions::new("/bin/sh", "/");
        inject_env(
            &mut opts2,
            2,
            Path::new("/tmp/fake-rt"),
            &shims,
            Path::new("/usr/bin/rush"),
            None,
            Some(OsStr::new("/bin/sh")),
        );
        let p2 = opts2
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .unwrap()
            .1
            .to_string_lossy()
            .into_owned();
        assert_eq!(p2, "/tmp/fake-shims");

        // `ensure_daemon` spawns the configured binary when neither rpc.sock nor rpc.fifo exists.
        let dir = PathBuf::from(format!("/tmp/hg-rush-ed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        ensure_daemon(&dir, Path::new("/usr/bin/true"));

        // Mock UDS server covers `set_gate` and `set_debug` directly.
        let sock = dir.join("rpc.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let mock = thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut line = String::new();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let _ = r.read_line(&mut line);
                let _ = s.write_all(b"{\"ok\":true}\n");
            }
        });
        set_gate(&dir, 4).unwrap();
        set_debug(&dir, "7", true).unwrap();
        mock.join().unwrap();
        let _ = fs::remove_file(&sock);

        // FIFO reply edge cases: blank newline -> UnexpectedEof, no reply -> TimedOut.
        let fifo_path = dir.join("rpc.fifo");
        mkfifo_0600(&fifo_path).unwrap();
        let req_f = open_fifo_rdwr(&fifo_path).unwrap();
        let dir_bg = dir.clone();
        let reader_thread = thread::spawn(move || {
            let mut r = BufReader::new(req_f.try_clone().unwrap());
            // 1. Reply with whitespace-only line -> `UnexpectedEof`.
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let reply_name = val["reply"].as_str().unwrap();
            let mut wf = open_fifo_wronly_nonblock(&dir_bg.join(reply_name)).unwrap();
            wf.write_all(b"   \n").unwrap();
            drop(wf);

            // 2. Consume second request without replying -> `TimedOut`.
            line.clear();
            r.read_line(&mut line).unwrap();
            drop(req_f);
        });
        let empty_err = rpc_roundtrip(&dir, &serde_json::json!({ "op": "status" })).unwrap_err();
        assert_eq!(empty_err.kind(), io::ErrorKind::UnexpectedEof);
        let timeout_err = rpc_roundtrip(&dir, &serde_json::json!({ "op": "status" })).unwrap_err();
        assert_eq!(timeout_err.kind(), io::ErrorKind::TimedOut);
        reader_thread.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "rush_place_tests.rs"]
mod place_tests;
