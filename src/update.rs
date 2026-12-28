//! `rusterm update`: installs a published release over the app that runs the
//! command (#461, docs/update.md).
//!
//! What it starts and what it asks come from the caller, so that a test gives
//! stand-ins and a home of its own. No variable of the environment changes an
//! address or a tool.

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::names::repository;

/// The programs that the update starts.
#[derive(Clone, Debug)]
pub(crate) struct Tools {
    pub curl: PathBuf,
    pub hdiutil: PathBuf,
    pub codesign: PathBuf,
    pub security: PathBuf,
    pub ditto: PathBuf,
    pub plutil: PathBuf,
    pub lsregister: PathBuf,
}

/// The app of one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Channel {
    pub cli: &'static str,
    pub app: &'static str,
    pub bundle_id: &'static str,
}

pub(crate) const MAIN: Channel = Channel {
    cli: crate::names::CLI,
    app: crate::names::APP,
    bundle_id: crate::names::BUNDLE_ID,
};

pub(crate) const PREVIEW: Channel = Channel {
    cli: crate::names::CLI_PREVIEW,
    app: crate::names::APP_PREVIEW,
    bundle_id: crate::names::BUNDLE_ID_PREVIEW,
};

/// Where one update works.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub tools: Tools,
    pub home: PathBuf,
    /// The bundle that the command runs from.
    pub app: PathBuf,
    pub channel: Channel,
    /// The name of the signing identity.
    pub identity: String,
}

/// The arguments of the command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub check: bool,
    pub yes: bool,
    pub version: Option<String>,
}

/// What is known of the one who started the command.
#[derive(Clone, Debug, Default)]
pub(crate) struct Caller {
    /// Standard input and output are both a terminal.
    pub terminal: bool,
    /// `CLAUDECODE` is set.
    pub claudecode: bool,
    /// The names of the programs above this one.
    pub parents: Vec<String>,
    /// What the tab of Rusterm runs, when the command runs in one.
    pub tab_program: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Question {
    /// Whether to install `newest` over the build `installed`.
    Version { installed: String, newest: String },
    /// Whether to install although there is no signing identity.
    Unsigned,
}

/// The `rustermd` that runs now.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rustermd {
    pub pid: u32,
    pub protocol: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Running {
    pub window: bool,
    pub rustermd: Option<Rustermd>,
    /// The tabs whose conversation is not resumed. `None`: nobody to ask.
    pub agy_tabs: Option<Vec<String>>,
    /// The profile whose tabs were read.
    pub agy_profile: Option<String>,
    /// The commit of the Rush daemon that answers.
    pub rush_daemon: Option<String>,
}

/// The points at which a test stops an update as a kill would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Downloaded,
    Copied,
    Signed,
    /// Right before the exchange.
    Prepared,
    Swapped,
    /// The old app is in its place.
    Kept,
    /// The new rush has its name, and `rush.sha` still names the old one.
    RushRenamed,
    /// The commands are done; Launch Services has not heard of the app.
    Switched,
}

/// What the update asks of the system and of the person.
pub(crate) trait Host {
    fn caller(&self) -> Caller;
    fn ask(&mut self, question: &Question) -> bool;
    /// Whether a process runs from a file below `folder`.
    fn in_use(&self, folder: &std::path::Path) -> bool;
    /// The app that macOS opens for this bundle id.
    fn opens(&self, bundle_id: &str) -> Option<PathBuf>;
    fn running(&self) -> Running;
    fn reached(&mut self, _step: Step) {}
    /// The installed build and the version that is about to be installed.
    fn found(&mut self, _installed: &str, _version: &str) {}
    /// An app that an earlier run left was kept at `at`, without knowing
    /// whether it is the old one.
    fn kept_unsure(&mut self, _at: &std::path::Path) {}
    /// An update that had been cut is finished, and this run goes on.
    fn resumed(&mut self, _report: &Report) {}
}

/// What is left to do after an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Open,
    Restart,
    StopAll,
}

/// What became of the command in `~/.local/bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Linked {
    Kept,
    Made,
    /// Something else is there.
    Foreign,
    /// It could not be made, and why.
    Failed(String),
}

/// What became of `~/.local/bin/rush`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Rushed {
    Updated,
    Current,
    Absent,
    /// Rusterm did not install it.
    Foreign,
    /// It has a fixed identity and the new one has none.
    KeptSigned,
}

#[derive(Clone, Debug)]
pub(crate) struct Report {
    pub version: String,
    /// The old app.
    pub kept: PathBuf,
    pub signed: bool,
    pub next: Next,
    pub agy_tabs: Option<Vec<String>>,
    pub link: Linked,
    pub rush: Rushed,
    /// Where the earlier rush was written.
    pub rush_previous: Option<PathBuf>,
    /// macOS asks for the permissions once more, and a full stop is needed.
    pub asks_again: bool,
    pub agy_profile: Option<String>,
    /// A Rush daemon of another commit still answers.
    pub old_rush_daemon: bool,
    /// What could not be cleaned up after a good update.
    pub warning: Option<String>,
    /// macOS would open this old copy for the bundle id.
    pub opens_old: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum Done {
    Nothing {
        installed: String,
        /// The installed app has no fixed identity.
        adhoc: bool,
        /// `~/.local/bin/rush` is another than the one of the app.
        rush_differs: bool,
    },
    Checked {
        installed: String,
        newest: String,
    },
    Declined,
    Updated(Report),
}

/// Why nothing, or not all, was done.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Preview has no published build.
    NoRelease,
    Agent,
    NoIdentity,
    /// Another update runs.
    Busy,
    /// The app is not one that can be updated, and why.
    Place(&'static str),
    Network,
    NotPublished(String),
    Checksum,
    Image(&'static str),
    Sign,
    /// The requirement of the signature holds a `cdhash`.
    Requirement,
    Program(&'static str),
    Failed(String),
}

/// The addresses are fixed. Nothing that a server says becomes a part of one,
/// except a tag that was read as a version.
const LATEST: &str = concat!(
    "https://api.github.com/repos/",
    repository!(),
    "/releases/latest"
);
const DOWNLOADS: &str = concat!("https://github.com/", repository!(), "/releases/download");
const FILES: &str = concat!("https://raw.githubusercontent.com/", repository!());

const RUSH_IDENTIFIER: &str = "com.faberline.rush";
/// The first release with rush inside the app.
const OLDEST: [u64; 3] = [0, 8, 0];
/// The download, the copy of it and the old app together stay well below this.
const ROOM: u64 = 500 * 1024 * 1024;
/// The first start of a new program can take long: macOS looks at it.
const PROBE: Duration = Duration::from_secs(30);
/// What curl needs behind a proxy. Nothing else of the environment is passed on.
pub(crate) const PASSED_ON: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

fn version_of(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut next = || {
        let part = parts.next()?;
        let digits =
            !part.is_empty() && part.len() <= 6 && part.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| part.parse().ok()).flatten()
    };
    let version = [next()?, next()?, next()?];
    parts.next().is_none().then_some(version)
}

/// Reads the arguments after `update`.
pub(crate) fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => options.check = true,
            "--yes" => options.yes = true,
            "--version" => {
                let version = args.next().ok_or("--version needs a version")?;
                if version_of(version).is_none_or(|v| v < OLDEST) {
                    return Err(format!(
                        "'{version}' is not a version from 0.8.0 on, such as 0.9.2"
                    ));
                }
                options.version = Some(version.clone());
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(options)
}

/// Whether an agent, or nobody at a terminal, started the command.
pub(crate) fn is_agent(caller: &Caller) -> bool {
    let agent = |name: &str| ["claude", "codex", "agy"].contains(&name);
    !caller.terminal
        || caller.claudecode
        || caller.parents.iter().any(|name| agent(name))
        || caller.tab_program.as_deref().is_some_and(agent)
}

fn failed(what: &str, why: impl std::fmt::Display) -> Stop {
    Stop::Failed(format!("{what}: {why}"))
}

/// A tool with an environment of its own.
fn tool(setup: &Setup, program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", &setup.home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null());
    for name in PASSED_ON {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn output(command: &mut Command) -> Option<Output> {
    command.output().ok()
}

fn succeeds(command: &mut Command) -> bool {
    output(command).is_some_and(|out| out.status.success())
}

/// curl, with no curlrc of the user and nothing but HTTPS.
fn curl(
    setup: &Setup,
    seconds: u32,
    url: &str,
    file: Option<&Path>,
) -> Result<Vec<u8>, Option<i32>> {
    let mut command = tool(setup, &setup.tools.curl);
    command.args([
        "-q",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--fail",
        "--silent",
        "--location",
        "--max-redirs",
        "5",
        "--max-filesize",
        "300000000",
        "--max-time",
    ]);
    command.arg(seconds.to_string());
    if let Some(file) = file {
        command.arg("--output").arg(file);
    }
    let out = output(command.arg(url)).ok_or(None)?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(out.status.code()),
    }
}

/// The newest published release.
fn newest(setup: &Setup) -> Result<String, Stop> {
    let body = curl(setup, 30, LATEST, None).map_err(|_| Stop::Network)?;
    let answer: Value = serde_json::from_slice(&body).map_err(|_| Stop::Network)?;
    answer["tag_name"]
        .as_str()
        .and_then(|tag| tag.strip_prefix('v'))
        .filter(|version| version_of(version).is_some())
        .map(str::to_owned)
        .ok_or(Stop::Network)
}

fn plist(setup: &Setup, app: &Path, key: &str) -> Option<String> {
    let mut command = tool(setup, &setup.tools.plutil);
    command
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"));
    let out = output(&mut command).filter(|out| out.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The app that is installed.
struct Installed {
    version: [u64; 3],
    build: String,
}

/// The build of `app` as a name of a folder.
fn build_of(setup: &Setup, app: &Path) -> String {
    plist(setup, app, "CFBundleVersion")
        .filter(|build| {
            !build.starts_with('.')
                && build.len() <= 64
                && build
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn writable(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: the string ends with a zero and lives for the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// The folders and names of one channel.
struct Folders {
    data: PathBuf,
    /// What one update makes. Spotlight does not look into it.
    staging: PathBuf,
    previous: PathBuf,
    bin: PathBuf,
    staged: PathBuf,
}

impl Folders {
    fn of(setup: &Setup) -> Self {
        let data = setup
            .home
            .join("Library/Application Support")
            .join(setup.channel.cli);
        let staging = data.join("update.noindex");
        Self {
            previous: data.join("previous.noindex"),
            bin: setup.home.join(".local/bin"),
            staged: staging.join(format!("{}.app", setup.channel.app)),
            staging,
            data,
        }
    }

    /// Says which steps of an update are still open. It is outside the
    /// staging folder, so it stays until the last one is done.
    fn mark(&self) -> PathBuf {
        self.data.join("update.pending")
    }

    /// A folder for the build `build` that holds no app yet.
    fn keep_folder(&self, setup: &Setup, build: &str) -> PathBuf {
        let app = format!("{}.app", setup.channel.app);
        std::iter::once(build.to_owned())
            .chain((2..).map(|n| format!("{build}-{n}")))
            .map(|name| self.previous.join(name))
            .find(|folder| !folder.join(&app).exists())
            .expect("a free name")
    }

    fn rush_file(&self, name: &str) -> PathBuf {
        self.bin.join(format!(".{name}.update"))
    }
}

fn installed(setup: &Setup, folders: &Folders) -> Result<Installed, Stop> {
    let app = &setup.app;
    let is_folder = fs::symlink_metadata(app).is_ok_and(|m| m.is_dir());
    if !is_folder || app.extension().is_none_or(|e| e != "app") {
        return Err(Stop::Place("the command does not run from an app"));
    }
    if plist(setup, app, "CFBundleIdentifier").as_deref() != Some(setup.channel.bundle_id) {
        return Err(Stop::Place("the app is not the one of this channel"));
    }
    let version = plist(setup, app, "CFBundleShortVersionString")
        .and_then(|v| version_of(&v))
        .ok_or(Stop::Place("the app has no version"))?;
    if app.to_string_lossy().contains("/AppTranslocation/") {
        return Err(Stop::Place(
            "macOS runs the app from a read-only place; move it to Applications first",
        ));
    }
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    if real(app).starts_with(real(&folders.data))
        || app
            .components()
            .any(|c| c.as_os_str() == "previous.noindex")
    {
        return Err(Stop::Place(
            "the app is a copy that an update kept, not the installed one",
        ));
    }
    let parent = app.parent().ok_or(Stop::Place("the app has no folder"))?;
    if !writable(parent) || !writable(app) {
        return Err(Stop::Place("the folder of the app cannot be written"));
    }
    // The exchange is one call only within one volume.
    let near = folders.data.ancestors().find_map(|p| fs::metadata(p).ok());
    let here = fs::metadata(parent).ok();
    if near.zip(here).is_none_or(|(a, b)| a.dev() != b.dev()) {
        return Err(Stop::Place(
            "the app is on another volume than the data folder",
        ));
    }
    Ok(Installed {
        version,
        build: build_of(setup, app),
    })
}

/// The commit of the rush in `app`.
fn rush_commit(app: &Path) -> Option<String> {
    let text = fs::read_to_string(app.join("Contents/Resources/rush.sha")).ok()?;
    Some(text.trim().to_owned())
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// What an update does with `~/.local/bin/rush`: the one of Preview, one that
/// is not there and one that Rusterm did not install stay as they are.
fn rush_wants(setup: &Setup, folders: &Folders, app: &Path) -> Rushed {
    let rush = folders.bin.join("rush");
    if setup.channel != MAIN || fs::symlink_metadata(&rush).is_err() {
        return Rushed::Absent;
    }
    if !is_file(&rush) || !is_file(&folders.bin.join("rush.sha")) {
        return Rushed::Foreign;
    }
    let has = fs::read_to_string(folders.bin.join("rush.sha")).ok();
    match has.map(|s| s.trim().to_owned()) == rush_commit(app) {
        true => Rushed::Current,
        false => Rushed::Updated,
    }
}

fn copy_program(from: &Path, to: &Path) -> std::io::Result<()> {
    let _ = fs::remove_file(to);
    fs::copy(from, to)?;
    fs::set_permissions(to, fs::Permissions::from_mode(0o755))
}

/// Puts the new files beside `rush`, so that a full disk shows before the app
/// is exchanged.
fn prepare_rush(folders: &Folders, new_app: &Path) -> Result<(), Stop> {
    let fail = |e| failed("cannot prepare ~/.local/bin/rush", e);
    let new = folders.rush_file("rush");
    copy_program(&new_app.join("Contents/Helpers/rush"), &new).map_err(fail)?;
    fs::write(
        folders.rush_file("rush.sha"),
        format!("{}\n", rush_commit(new_app).unwrap_or_default()),
    )
    .map_err(fail)?;
    copy_program(
        &folders.bin.join("rush"),
        &folders.rush_file("rush.previous"),
    )
    .map_err(fail)
}

/// Renames the prepared files into place. `rush.sha` goes last: without it the
/// next run does this again. When a step fails, `rush` and `rush.previous` are
/// as they were.
fn switch_rush(folders: &Folders, host: &mut dyn Host) -> Result<(), Stop> {
    let fail = |e| failed("cannot replace ~/.local/bin/rush", e);
    let bin = |name: &str| folders.bin.join(name);
    let put = |name: &str| fs::rename(folders.rush_file(name), bin(name));
    let commit = |file: &Path| fs::read_to_string(file).unwrap_or_default();
    // The same commit again is no earlier version.
    // Nor is the new program, which a cut update can have left in place.
    let bytes = |file: &Path| fs::read(file).ok();
    let saves = commit(&bin("rush.sha")) != commit(&folders.rush_file("rush.sha"))
        && bytes(&bin("rush")) != bytes(&folders.rush_file("rush"));
    let before = folders.rush_file("rush.before");
    let previous_before = folders.rush_file("rush.previous.before");
    let had_previous = is_file(&bin("rush.previous"));
    copy_program(&bin("rush"), &before).map_err(fail)?;
    if had_previous {
        copy_program(&bin("rush.previous"), &previous_before).map_err(fail)?;
    }

    let done = (|| {
        if saves {
            put("rush.previous")?;
        }
        put("rush")?;
        host.reached(Step::RushRenamed);
        put("rush.sha")
    })();
    done.map_err(|e| {
        let _ = fs::rename(&before, bin("rush"));
        if saves && had_previous {
            let _ = fs::rename(&previous_before, bin("rush.previous"));
        } else if saves {
            let _ = fs::remove_file(bin("rush.previous"));
        }
        fail(e)
    })
}

fn drop_rush_files(folders: &Folders) {
    for name in [
        "rush",
        "rush.sha",
        "rush.previous",
        "rush.before",
        "rush.previous.before",
    ] {
        let _ = fs::remove_file(folders.rush_file(name));
    }
}

/// Exchanges two folders in one call, so that each path has an app at each
/// moment.
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    let text = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
    let (a, b) = (text(a)?, text(b)?);
    // SAFETY: both strings end with a zero and live for the call.
    match unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The exchange that a mark is about.
#[derive(serde::Serialize, serde::Deserialize)]
struct Exchange {
    /// The inode of the new app.
    inode: u64,
    version: String,
    /// Its CFBundleVersion.
    build: String,
    commit: String,
    protocol: u32,
    /// The folder that the old app goes to.
    kept_in: PathBuf,
    rush: Rushed,
    signed: bool,
    asks_again: bool,
}

/// `None`: no mark, or one that cannot be read. `Some(None)`: nothing has been
/// exchanged yet.
fn read_mark(folders: &Folders) -> Option<Option<Exchange>> {
    serde_json::from_slice(&fs::read(folders.mark()).ok()?).ok()
}

/// The mark is replaced in one step: it is never half written.
fn write_mark(folders: &Folders, exchange: Option<&Exchange>) -> Result<(), Stop> {
    let part = folders.data.join("update.pending.part");
    serde_json::to_vec(&exchange)
        .map_err(std::io::Error::from)
        .and_then(|text| fs::write(&part, text))
        .and_then(|()| fs::rename(&part, folders.mark()))
        .map_err(|e| failed("cannot write in the data folder", e))
}

fn inode(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|meta| meta.ino())
}

/// The new app of `exchange` is at the installed path. The folder alone does
/// not say it: scripts/bundle-app.sh writes another build into the same one.
fn is_exchanged(setup: &Setup, exchange: &Exchange) -> bool {
    inode(&setup.app) == Some(exchange.inode)
        && plist(setup, &setup.app, "CFBundleShortVersionString").as_deref()
            == Some(exchange.version.as_str())
        && build_of(setup, &setup.app) == exchange.build
        && rush_commit(&setup.app).as_deref() == Some(exchange.commit.as_str())
}

/// In a kept folder whose app nobody can tell apart: no later update removes it.
const UNSURE: &str = "unsure";

/// Ends what an earlier run left in the staging folder. An app there is either
/// a new one that was never exchanged, which goes, or the old one, which is
/// kept. Without a readable mark it is kept as well.
fn tidy(setup: &Setup, folders: &Folders, host: &mut dyn Host) -> Result<(), Stop> {
    let image = folders.staging.join("image");
    if fs::read_dir(&image).is_ok_and(|mut d| d.next().is_some()) {
        let mut command = tool(setup, &setup.tools.hdiutil);
        succeeds(command.args(["detach", "-force"]).arg(&image));
    }
    if let Some(staged) = inode(&folders.staged) {
        let mark = read_mark(folders);
        let unsure = mark.is_none();
        let old = match mark {
            Some(None) => false,
            Some(Some(exchange)) => exchange.inode != staged,
            None => true,
        };
        if old {
            let folder = folders.keep_folder(setup, &build_of(setup, &folders.staged));
            let kept = folder.join(format!("{}.app", setup.channel.app));
            fs::create_dir_all(&folder)
                .and_then(|()| match unsure {
                    true => fs::write(folder.join(UNSURE), ""),
                    false => Ok(()),
                })
                .and_then(|()| fs::rename(&folders.staged, &kept))
                .map_err(|e| failed("cannot keep the old app", e))?;
            if unsure {
                host.kept_unsure(&kept);
            }
        }
    }
    // Never into an image that is still mounted.
    if fs::read_dir(&image).is_ok_and(|mut d| d.next().is_some()) {
        return Err(Stop::Failed("the disk image is still mounted".to_owned()));
    }
    drop_rush_files(folders);
    match fs::remove_dir_all(&folders.staging) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(failed("cannot remove what an earlier update left", e))
        }
        _ => Ok(()),
    }
}

/// One update at a time. The system frees the lock when the process ends.
fn lock(folders: &Folders) -> Result<fs::File, Stop> {
    fs::create_dir_all(&folders.data).map_err(|e| failed("cannot make the data folder", e))?;
    let file = fs::File::options()
        .create(true)
        .append(true)
        .open(folders.data.join("update.lock"))
        .map_err(|e| failed("cannot open the lock", e))?;
    file.try_lock().map_err(|_| Stop::Busy)?;
    Ok(file)
}

fn has_identity(setup: &Setup) -> bool {
    let mut command = tool(setup, &setup.tools.security);
    command.args(["find-identity", "-v", "-p", "codesigning"]);
    output(&mut command).is_some_and(|out| {
        out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains(&format!("\"{}\"", setup.identity))
    })
}

fn room(folder: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the string ends with a zero, and the call fills `stat` when it
    // returns 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    Some(u64::from(stat.f_bavail).saturating_mul(stat.f_frsize))
}

fn sha256(file: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(file)?;
    let mut hash = Sha256::new();
    let mut part = [0; 64 * 1024];
    loop {
        let read = file.read(&mut part)?;
        if read == 0 {
            break;
        }
        hash.update(&part[..read]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The DMG of `version` and the commit of its rush.
fn download(setup: &Setup, folders: &Folders, version: &str) -> Result<(PathBuf, String), Stop> {
    let name = format!("{}-{version}-arm64.dmg", setup.channel.app);
    let fetch = |url: String, file: &Path, seconds: u32| {
        curl(setup, seconds, &url, Some(file)).map_err(|code| match code {
            // The server has no such file.
            Some(22) => Stop::NotPublished(version.to_owned()),
            Some(23) => Stop::Failed("cannot write the download; is the disk full?".to_owned()),
            _ => Stop::Network,
        })
    };
    let dmg = folders.staging.join(&name);
    let sum = folders.staging.join(format!("{name}.sha256"));
    let pair = folders.staging.join("rush.pair");
    let release = format!("{DOWNLOADS}/v{version}/{name}");
    fetch(format!("{release}.sha256"), &sum, 60)?;
    fetch(release, &dmg, 900)?;
    let said = fs::read_to_string(&sum).map_err(|_| Stop::Checksum)?;
    let mut said = said.split_whitespace();
    let (want, of) = (said.next(), said.next());
    let found = sha256(&dmg).map_err(|e| failed("cannot read the download", e))?;
    if want != Some(found.as_str()) || of != Some(name.as_str()) {
        return Err(Stop::Checksum);
    }
    fetch(format!("{FILES}/v{version}/rush.pair"), &pair, 60)?;
    let pair = fs::read_to_string(&pair).map_err(|_| Stop::Image("rush.pair"))?;
    let line = |key: &str| pair.lines().find_map(|line| line.strip_prefix(key));
    let commit =
        line("commit=").filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()));
    match (line("tag="), commit) {
        (Some(tag), Some(commit)) if tag == format!("v{version}") => Ok((dmg, commit.to_owned())),
        _ => Err(Stop::Image(
            "rush.pair of the release does not name this version",
        )),
    }
}

/// Looks at the app in the mounted image. Nothing in it is run.
fn check_image(setup: &Setup, app: &Path, version: &str, commit: &str) -> Result<(), Stop> {
    let folder = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let folders = [
        "",
        "Contents",
        "Contents/MacOS",
        "Contents/Helpers",
        "Contents/Resources",
    ];
    if !folders.iter().all(|part| folder(&app.join(part))) {
        return Err(Stop::Image("it holds no app of the expected form"));
    }
    let exe = format!("Contents/MacOS/{}", setup.channel.cli);
    let files = [
        "Contents/Info.plist",
        "Contents/Helpers/rush",
        "Contents/Resources/rush.sha",
        &exe,
    ];
    if !files.iter().all(|file| is_file(&app.join(file))) {
        return Err(Stop::Image("a file of the app is not there or is a link"));
    }
    for (key, want) in [
        ("CFBundleIdentifier", setup.channel.bundle_id),
        ("CFBundleName", setup.channel.app),
        ("CFBundleExecutable", setup.channel.cli),
        ("CFBundleShortVersionString", version),
    ] {
        if plist(setup, app, key).as_deref() != Some(want) {
            return Err(Stop::Image("the app is not the one that was asked for"));
        }
    }
    match rush_commit(app).as_deref() == Some(commit) {
        true => Ok(()),
        false => Err(Stop::Image("its rush is not the one of the release")),
    }
}

/// Takes the app out of the image.
fn unpack(
    setup: &Setup,
    folders: &Folders,
    dmg: &Path,
    version: &str,
    commit: &str,
) -> Result<(), Stop> {
    let hdiutil = || tool(setup, &setup.tools.hdiutil);
    if !succeeds(hdiutil().arg("verify").arg(dmg)) {
        return Err(Stop::Image("hdiutil does not verify it"));
    }
    let image = folders.staging.join("image");
    fs::create_dir_all(&image).map_err(|e| failed("cannot make a folder", e))?;
    let mut attach = hdiutil();
    attach.args([
        "attach",
        "-readonly",
        "-nobrowse",
        "-noautoopen",
        "-mountpoint",
    ]);
    if !succeeds(attach.arg(&image).arg(dmg)) {
        return Err(Stop::Image("it cannot be mounted"));
    }
    let app = image.join(format!("{}.app", setup.channel.app));
    let copied = check_image(setup, &app, version, commit).and_then(|()| {
        let mut ditto = tool(setup, &setup.tools.ditto);
        match succeeds(ditto.arg(&app).arg(&folders.staged)) {
            true => Ok(()),
            false => Err(Stop::Failed(
                "cannot copy the app; is the disk full?".to_owned(),
            )),
        }
    });
    // Something such as Spotlight can hold a new image for a moment.
    let detached = (0..5).any(|attempt| {
        std::thread::sleep(Duration::from_secs(attempt));
        succeeds(hdiutil().arg("detach").arg(&image))
    });
    if !detached {
        succeeds(hdiutil().args(["detach", "-force"]).arg(&image));
    }
    copied
}

/// The designated requirement of an app, a program or a process (`+<pid>`).
pub(crate) fn requirement(setup: &Setup, of: &std::ffi::OsStr) -> Option<String> {
    let mut command = tool(setup, &setup.tools.codesign);
    let out = output(command.args(["-d", "-r-"]).arg(of)).filter(|out| out.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|line| line.contains("designated =>"))?;
    Some(line.trim_start_matches("# ").to_owned())
}

/// Signs rush, then the app, without `--deep`: that would sign rush again
/// under the name of its file.
fn sign(setup: &Setup, app: &Path, identity: bool) -> Result<(), Stop> {
    let codesign = || tool(setup, &setup.tools.codesign);
    let rush = app.join("Contents/Helpers/rush");
    if identity {
        let mut first = codesign();
        first.args(["--force", "--identifier", RUSH_IDENTIFIER, "--sign"]);
        let mut then = codesign();
        then.args(["--force", "--sign"]);
        if !succeeds(first.arg(&setup.identity).arg(&rush))
            || !succeeds(then.arg(&setup.identity).arg(app))
        {
            return Err(Stop::Sign);
        }
    }
    if !succeeds(codesign().args(["--verify", "--deep", "--strict"]).arg(app)) {
        return Err(Stop::Sign);
    }
    if identity {
        for signed in [app, &rush] {
            let found = requirement(setup, signed.as_os_str()).ok_or(Stop::Requirement)?;
            if found.contains("cdhash") {
                return Err(Stop::Requirement);
            }
        }
    }
    Ok(())
}

/// The output of a program that ends within [`PROBE`].
fn answer(command: &mut Command) -> Option<Vec<u8>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > PROBE {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut said = Vec::new();
    // A version report is a few hundred bytes.
    child
        .stdout
        .take()?
        .take(16 * 1024)
        .read_to_end(&mut said)
        .ok()?;
    Some(said)
}

/// Runs the checked programs for their versions, with an empty home folder.
/// Returns the protocol of the new rustermd.
fn run_new(folders: &Folders, setup: &Setup, version: &str, commit: &str) -> Result<u32, Stop> {
    let home = folders.staging.join("home");
    fs::create_dir_all(&home).map_err(|e| failed("cannot make a folder", e))?;
    let report = |program: PathBuf| -> Option<Value> {
        let mut command = Command::new(program);
        command
            .args(["--version", "--json"])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env(crate::names::var!("VERSION_SKIP_RUSH"), "1")
            .stdin(Stdio::null());
        serde_json::from_slice(&answer(&mut command)?).ok()
    };
    let exe = folders
        .staged
        .join("Contents/MacOS")
        .join(setup.channel.cli);
    let app = report(exe).ok_or(Stop::Program("the new program does not answer"))?;
    if app["version"] != version || app["expected_rush_sha"] != commit {
        return Err(Stop::Program("the new program is not the release"));
    }
    let protocol = app["rustermd_protocol"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .ok_or(Stop::Program("the new program names no protocol"))?;
    let rush = report(folders.staged.join("Contents/Helpers/rush"))
        .ok_or(Stop::Program("the new rush does not answer"))?;
    if rush["version"] != version || rush["git_sha"] != commit || rush["dirty"] != false {
        return Err(Stop::Program("the new rush is not the one of the release"));
    }
    Ok(protocol)
}

fn link(setup: &Setup, folders: &Folders) -> Linked {
    let link = folders.bin.join(setup.channel.cli);
    let target = setup.app.join("Contents/MacOS").join(setup.channel.cli);
    if fs::symlink_metadata(&link).is_ok() {
        let same = fs::read_link(&link)
            .is_ok_and(|to| to == target || to.canonicalize().ok() == target.canonicalize().ok());
        return if same { Linked::Kept } else { Linked::Foreign };
    }
    let made =
        fs::create_dir_all(&folders.bin).and_then(|()| std::os::unix::fs::symlink(&target, &link));
    match made {
        Ok(()) => Linked::Made,
        Err(e) => Linked::Failed(e.to_string()),
    }
}

/// Removes the older copies from which no program runs.
fn drop_older(folders: &Folders, kept: &Path, host: &dyn Host) {
    for entry in fs::read_dir(&folders.previous)
        .into_iter()
        .flatten()
        .flatten()
    {
        let folder = entry.path();
        if folder != kept && !folder.join(UNSURE).exists() && !host.in_use(&folder) {
            let _ = fs::remove_dir_all(&folder);
        }
    }
}

/// A signature that stays the same from one build to the next.
fn is_fixed(setup: &Setup, of: &Path) -> bool {
    requirement(setup, of.as_os_str()).is_some_and(|found| !found.contains("cdhash"))
}

fn next(setup: &Setup, running: &Running, protocol: u32, asks_again: bool) -> Next {
    let Some(daemon) = running.rustermd else {
        return match running.window {
            true => Next::Restart,
            false => Next::Open,
        };
    };
    let new = requirement(setup, setup.app.as_os_str());
    let old = requirement(setup, &OsString::from(format!("+{}", daemon.pid)));
    match !asks_again && daemon.protocol == Some(protocol) && new.is_some() && new == old {
        true => Next::Restart,
        false => Next::StopAll,
    }
}

fn newest_or_named(setup: &Setup, options: &Options) -> Result<String, Stop> {
    match &options.version {
        Some(version) => Ok(version.clone()),
        None => newest(setup),
    }
}

/// The exchange that was made and whose other steps are still open.
fn open_exchange(setup: &Setup, folders: &Folders) -> Option<Exchange> {
    read_mark(folders)
        .flatten()
        .filter(|open| is_exchanged(setup, open))
}

/// Ends what an earlier run left, under the lock. Returns the report of an
/// update that had been cut.
fn settle(setup: &Setup, folders: &Folders, host: &mut dyn Host) -> Result<Option<Report>, Stop> {
    tidy(setup, folders, host)?;
    match open_exchange(setup, folders) {
        Some(open) => Ok(Some(resume(setup, folders, host, &open))),
        None => {
            let _ = fs::remove_file(folders.mark());
            Ok(None)
        }
    }
}

pub(crate) fn run(setup: &Setup, options: &Options, host: &mut dyn Host) -> Result<Done, Stop> {
    // There is no published build of Preview, and none is made from the main one.
    if setup.channel != MAIN {
        return Err(Stop::NoRelease);
    }
    let folders = Folders::of(setup);
    let old = installed(setup, &folders)?;
    let agent = is_agent(&host.caller());
    let mut held = None;
    let mut finished = None;
    let left = inode(&folders.staged).is_some() || folders.mark().exists();
    // Before anything that can fail or be refused: what a cut update left open
    // is done first.
    if !options.check && left {
        if agent && !options.yes {
            if open_exchange(setup, &folders).is_some() {
                return Err(Stop::Agent);
            }
        } else {
            held = Some(lock(&folders)?);
            finished = settle(setup, &folders, host)?;
        }
    }

    // A report that the run does not end with is said before it goes on.
    let say = |finished: &mut Option<Report>, host: &mut dyn Host| {
        if let Some(report) = finished.take() {
            host.resumed(&report);
        }
    };
    let version = match newest_or_named(setup, options) {
        Ok(version) => version,
        Err(stop) => {
            say(&mut finished, host);
            return Err(stop);
        }
    };
    if options.check {
        return Ok(Done::Checked {
            installed: old.build,
            newest: version,
        });
    }
    let wanted = version_of(&version).ok_or(Stop::Network)?;
    let is_new = |old: &Installed| options.version.is_some() || old.version < wanted;
    let nothing = |old: Installed| Done::Nothing {
        adhoc: !is_fixed(setup, &setup.app),
        rush_differs: rush_wants(setup, &folders, &setup.app) == Rushed::Updated,
        installed: old.build,
    };
    if !is_new(&old) {
        if let Some(report) = finished {
            return Ok(Done::Updated(report));
        }
        // Only an agent without `--yes` has left something here.
        if left && held.is_none() {
            return Err(Stop::Agent);
        }
        return Ok(nothing(old));
    }
    say(&mut finished, host);
    if agent && !options.yes {
        return Err(Stop::Agent);
    }
    host.found(&old.build, &version);
    let identity = has_identity(setup);
    if !identity {
        // `--yes` never answers this: without a signature macOS asks for the
        // permissions again and again.
        if agent {
            return Err(Stop::NoIdentity);
        }
        if !host.ask(&Question::Unsigned) {
            return Ok(Done::Declined);
        }
    }
    let question = Question::Version {
        installed: old.build.clone(),
        newest: version.clone(),
    };
    if !options.yes && !host.ask(&question) {
        return Ok(Done::Declined);
    }

    if held.is_none() {
        held = Some(lock(&folders)?);
    }
    if let Some(report) = settle(setup, &folders, host)? {
        host.resumed(&report);
    }
    // Another run can have installed it while this one asked.
    let old = installed(setup, &folders)?;
    if !is_new(&old) {
        return Ok(nothing(old));
    }
    let done = install(setup, &folders, host, &old, &version, identity);
    // A kill skips this, and the next run does it. The mark goes after the
    // staging folder: it says what the app there is.
    let tidied = tidy(setup, &folders, host);
    if done.is_err() && tidied.is_ok() && open_exchange(setup, &folders).is_none() {
        let _ = fs::remove_file(folders.mark());
    }
    let mut report = done?;
    report.warning = tidied.err().map(|stop| match stop {
        Stop::Failed(why) => why,
        _ => "cannot clean up after the update".to_owned(),
    });
    drop(held);
    Ok(Done::Updated(report))
}

fn install(
    setup: &Setup,
    folders: &Folders,
    host: &mut dyn Host,
    old: &Installed,
    version: &str,
    identity: bool,
) -> Result<Report, Stop> {
    let make =
        |folder: &Path| fs::create_dir_all(folder).map_err(|e| failed("cannot make a folder", e));
    make(&folders.staging)?;
    write_mark(folders, None)?;
    let _ = fs::set_permissions(&folders.staging, fs::Permissions::from_mode(0o700));
    if room(&folders.staging).is_some_and(|free| free < ROOM) {
        return Err(Stop::Failed("less than 500 MB are free".to_owned()));
    }
    let (dmg, commit) = download(setup, folders, version)?;
    host.reached(Step::Downloaded);
    unpack(setup, folders, &dmg, version, &commit)?;
    host.reached(Step::Copied);
    sign(setup, &folders.staged, identity)?;
    host.reached(Step::Signed);
    let protocol = run_new(folders, setup, version, &commit)?;

    let mut rush = rush_wants(setup, folders, &folders.staged);
    if rush == Rushed::Updated && !identity && is_fixed(setup, &folders.bin.join("rush")) {
        rush = Rushed::KeptSigned;
    }
    if rush == Rushed::Updated {
        prepare_rush(folders, &folders.staged)?;
    }
    // macOS knows an app by its requirement: with another one it asks again.
    let asks_again = !is_fixed(setup, &setup.app)
        || requirement(setup, setup.app.as_os_str())
            != requirement(setup, folders.staged.as_os_str());
    let keep = folders.keep_folder(setup, &old.build);
    let kept = keep.join(format!("{}.app", setup.channel.app));
    make(&keep)?;
    let tabs = folders.data.join("workspaces.json");
    if tabs.exists() {
        let copy = keep.join("workspaces.json");
        fs::copy(&tabs, &copy)
            .and_then(|_| fs::set_permissions(&copy, fs::Permissions::from_mode(0o600)))
            .map_err(|e| failed("cannot keep a copy of the tabs", e))?;
    }
    let open = Exchange {
        inode: inode(&folders.staged)
            .ok_or_else(|| Stop::Failed("cannot read the new app".to_owned()))?,
        version: version.to_owned(),
        build: build_of(setup, &folders.staged),
        commit,
        protocol,
        kept_in: keep.clone(),
        rush,
        signed: identity,
        asks_again,
    };
    write_mark(folders, Some(&open))?;
    host.reached(Step::Prepared);

    if let Err(e) = exchange(&folders.staged, &setup.app) {
        let _ = fs::remove_dir_all(&keep);
        return Err(failed("cannot exchange the app", e));
    }
    host.reached(Step::Swapped);
    fs::rename(&folders.staged, &kept)
        .map_err(|e| failed("the new app is installed; cannot keep the old one", e))?;
    host.reached(Step::Kept);

    if open.rush == Rushed::Updated {
        if let Err(stop) = switch_rush(folders, host) {
            exchange(&kept, &setup.app).map_err(|e| failed("cannot bring the old app back", e))?;
            let _ = fs::remove_dir_all(&keep);
            return Err(stop);
        }
    }
    Ok(finish(setup, folders, host, &open))
}

/// Ends an update that was cut after the app had been exchanged. The new app
/// is in place, so a rush that cannot be replaced is only a warning.
fn resume(setup: &Setup, folders: &Folders, host: &mut dyn Host, open: &Exchange) -> Report {
    let mut rush = open.rush;
    let mut warning = None;
    if rush == Rushed::Updated {
        match rush_wants(setup, folders, &setup.app) {
            Rushed::Updated => {
                let done =
                    prepare_rush(folders, &setup.app).and_then(|()| switch_rush(folders, host));
                drop_rush_files(folders);
                if let Err(stop) = done {
                    rush = Rushed::Current;
                    warning = Some(match stop {
                        Stop::Failed(why) => why,
                        _ => "cannot replace ~/.local/bin/rush".to_owned(),
                    });
                }
            }
            // The cut run had replaced it.
            Rushed::Current => {}
            // It is gone, or no longer one that Rusterm installed.
            other => rush = other,
        }
    }
    let mut report = finish(setup, folders, host, open);
    if rush != Rushed::Updated {
        report.rush = rush;
        report.rush_previous = None;
    }
    report.warning = warning;
    report
}

/// The steps after the app and rush are in place. Each can be done twice, and
/// none of them takes the update back.
fn finish(setup: &Setup, folders: &Folders, host: &mut dyn Host, open: &Exchange) -> Report {
    host.reached(Step::Switched);
    let link = link(setup, folders);
    let kept = open.kept_in.join(format!("{}.app", setup.channel.app));

    // Launch Services follows a folder that moved: the old app is taken out
    // before the new one is made known.
    let lsregister = || tool(setup, &setup.tools.lsregister);
    for gone in [&folders.staged, &kept] {
        succeeds(lsregister().arg("-u").arg(gone));
    }
    succeeds(lsregister().arg("-f").arg(&setup.app));
    drop_older(folders, &open.kept_in, host);

    let running = host.running();
    let previous = folders.bin.join("rush.previous");
    let report = Report {
        version: open.version.clone(),
        signed: open.signed,
        next: next(setup, &running, open.protocol, open.asks_again),
        agy_tabs: running.agy_tabs,
        agy_profile: running.agy_profile,
        rush_previous: (open.rush == Rushed::Updated && is_file(&previous)).then_some(previous),
        asks_again: open.asks_again,
        old_rush_daemon: running.rush_daemon.is_some_and(|sha| sha != open.commit),
        link,
        rush: open.rush,
        opens_old: host
            .opens(setup.channel.bundle_id)
            .filter(|app| app.starts_with(&folders.data)),
        kept,
        warning: None,
    };
    let _ = fs::remove_file(folders.mark());
    report
}
