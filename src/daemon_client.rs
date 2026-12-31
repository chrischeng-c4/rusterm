//! Client & [`SessionTransport`] implementation for connecting `Rusterm.app`
//! (or CLI subcommands) to a running `rustermd` daemon over UDS.
//!
//! Dropping [`DaemonSessionTransport`] or [`DaemonClient`] closes only the UDS
//! client connection and NEVER sends `SIGHUP` or terminates daemon-owned PTYs.

use crate::names::{CLI, DAEMON};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use crate::daemon::{
    DaemonLayout, DaemonPush, DaemonRequest, DaemonResponse, DaemonStatus, HelloInfo,
    ProgramStatusReply, SessionInfo, SpawnSessionRequest, DAEMON_PROTOCOL_VERSION,
};
use crate::deliver::{try_now, Answer, Direct, Message};
use crate::live::SessionId;
use crate::old_install::{background_job, is_service, MacProcesses, Process, Processes};
use crate::rush_bridge::TelemetrySnapshot;
use crate::tab_id;
use crate::terminal::{
    Cell, CellFlags, Color, ExitStatus, KeyboardFlags, LogicalLine, MouseMode, Position,
    ProgramStatus, Prompt, SearchMatch, Size, Snapshot,
};
use crate::transport::{
    ClearDone, CopyDone, FollowDone, Hold, MakeSteps, Now, SearchDone, SentDone, SessionTransport,
};

pub(crate) const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a request without an end of its own looks whether to stop.
const LOOK_UP: Duration = Duration::from_millis(200);
/// How long the list of shells may take after the answer to a start was lost.
/// The thread of the window can be the one that waits.
const LIST: Duration = Duration::from_secs(2);
/// The most requests without an end of their own at a time.
const PATIENT: usize = 24;
/// The most connections that are kept while no request uses them.
const IDLE_CONNECTIONS: usize = 4;
/// The most that one read of an answer takes. A screen is about 1 MB. Each
/// connection keeps this memory.
const READ_SIZE: usize = 256 * 1024;
const AUTO_SPAWN_TIMEOUT: Duration = Duration::from_secs(5);
const AUTO_SPAWN_POLL: Duration = Duration::from_millis(30);

/// The connect error of [`DaemonClient::connect_or_spawn`] while the previous
/// rustermd is stopping.
const STILL_STOPPING: &str = concat!(crate::names::daemon!(), " is still stopping");

// A rustermd that is stopping accepts no connection, so from outside it looks
// like one that hangs. The client that stops it therefore writes, before the
// request goes out, what has to end: one `daemon pid start-time` line and one
// `program pid start-time` line for each program of a tab and each `claude`
// below them that ends with its tab.

/// How long a tab program that outlives rustermd is waited for, from the stop.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// For this long after the stop a rustermd that answers may still get it.
const SETTLE: Duration = Duration::from_secs(2);
/// How long a rustermd that serves may take to say hello.
const PROBE: Duration = Duration::from_millis(300);
/// A claim to reopen is for the windows of one stop.
const CLAIM: Duration = Duration::from_secs(10);

fn beside(socket: &Path, suffix: &str) -> PathBuf {
    let mut path = socket.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn record_path(socket: &Path) -> PathBuf {
    beside(socket, ".stopping")
}

#[derive(Default)]
struct Record {
    rustermd: Option<Process>,
    programs: Vec<Process>,
}

/// What a stop of the rustermd with this status has to end.
fn to_end(status: &DaemonStatus) -> Record {
    // An in-process server of a test ends nothing but itself.
    if status.daemon_pid == std::process::id() {
        return Record::default();
    }
    let all = MacProcesses.list().unwrap_or_default();
    let table: HashMap<u32, &Process> = all.iter().map(|p| (p.pid, p)).collect();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut programs: HashMap<u32, Process> = HashMap::new();
    for session in status.sessions.iter().filter(|s| s.exit.is_none()) {
        let Some(tab) = session.pid else {
            continue;
        };
        let sessions = home
            .as_deref()
            .map(|home| session.binding.config(home).join("sessions"));
        // A `claude` that lives on after its tab by design.
        let stays = |process: &Process| {
            let args = MacProcesses.args(process.pid).unwrap_or_default();
            is_service(&args)
                || sessions.as_ref().is_some_and(|dir| {
                    let file = dir.join(format!("{}.json", process.pid));
                    background_job(&file, process.started_us) == Ok(true)
                })
        };
        for process in &all {
            // It and its parents up to the tab program.
            let mut chain = vec![process];
            while let Some(last) = chain.last() {
                if last.pid == tab || chain.len() > all.len() {
                    break;
                }
                match table.get(&last.ppid) {
                    Some(parent) => chain.push(parent),
                    None => break,
                }
            }
            if chain.last().is_none_or(|top| top.pid != tab)
                || (process.pid != tab && !is_claude(process, sessions.as_deref()))
                || chain.iter().any(|process| stays(process))
                // Of another user: it could not be told from a later one.
                || process.started_us == 0
            {
                continue;
            }
            programs.insert(process.pid, process.clone());
        }
    }
    Record {
        rustermd: MacProcesses.one(status.daemon_pid),
        programs: programs.into_values().collect(),
    }
}

/// Whether the program of `process` is Claude Code. A name among its
/// arguments, as in `vim claude`, does not count.
fn is_claude(process: &Process, sessions: Option<&Path>) -> bool {
    let args = MacProcesses.args(process.pid).unwrap_or_default();
    let named = args.first().is_some_and(|program| {
        Path::new(program)
            .file_name()
            .is_some_and(|name| name == "claude")
            || program.contains("/claude/")
    });
    // Installed with npm it is `node`, and has a session file.
    named || sessions.is_some_and(|dir| dir.join(format!("{}.json", process.pid)).is_file())
}

fn write_record(socket: &Path, record: &Record) -> io::Result<()> {
    let Some(rustermd) = &record.rustermd else {
        return Ok(());
    };
    let mut text = format!("daemon {} {}\n", rustermd.pid, rustermd.started_us);
    for process in &record.programs {
        text.push_str(&format!("program {} {}\n", process.pid, process.started_us));
    }
    let path = record_path(socket);
    let _ = fs::remove_file(beside(socket, ".reopen"));
    let _ = fs::remove_file(&path);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// Whether a rustermd at `socket` answers a greeting, as one that serves does.
fn answers(socket: &Path) -> bool {
    let greeted = || -> io::Result<()> {
        let mut conn = RpcConn::connect(socket)?;
        conn.reader.get_ref().set_read_timeout(Some(PROBE))?;
        conn.call(&DaemonRequest::Hello {
            client_protocol: DAEMON_PROTOCOL_VERSION,
        })
        .map(drop)
    };
    greeted().is_ok()
}

/// How long ago a file was written. A time ahead of the clock, which is what
/// a clock that was set back leaves, is an old one: it must not hold a window
/// for ever. A small step ahead is the clock moving by itself.
fn age(found: &fs::Metadata) -> Duration {
    found
        .modified()
        .ok()
        .map_or(Duration::MAX, |at| match at.elapsed() {
            Ok(age) => age,
            Err(ahead) if ahead.duration() < Duration::from_secs(1) => Duration::ZERO,
            Err(_) => Duration::MAX,
        })
}

/// Whether a rustermd at `socket` was told to stop and has not ended, or ended
/// and a program of its tabs has not, less than `limit` after the stop. No
/// other rustermd may start and no tab may open then.
pub(crate) fn still_ending_within(socket: &Path, limit: Duration) -> bool {
    let path = record_path(socket);
    // Only a file that this user wrote counts.
    let Some(found) = fs::symlink_metadata(&path)
        .ok()
        .filter(|found| found.is_file() && found.uid() == crate::peer::own_uid())
    else {
        return false;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let age = age(&found);
    let lives = |line: &str| {
        let (pid, started) = line.split_once(' ')?;
        let process = MacProcesses.one(pid.parse().ok()?)?;
        Some(process.started_us == started.parse::<u64>().ok()?)
    };
    let mut programs = false;
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("daemon", process)) if lives(process) == Some(true) => {
                return age < SETTLE || !answers(socket);
            }
            Some(("program", process)) => programs |= lives(process) == Some(true),
            _ => {}
        }
    }
    // A rustermd that someone else started meanwhile is used as usual.
    if programs && age < limit {
        return UnixStream::connect(socket).is_err();
    }
    // Nobody is shut out because one program lives on: the check before a
    // resume holds its conversation back.
    let _ = fs::remove_file(&path);
    false
}

pub(crate) fn still_ending(socket: &Path) -> bool {
    still_ending_within(socket, STOP_TIMEOUT)
}

/// Waits up to `moment` for a stop to end. `true` when it has not.
pub(crate) fn still_ending_after(socket: &Path, moment: Duration) -> bool {
    let deadline = Instant::now() + moment;
    while still_ending(socket) {
        if Instant::now() >= deadline {
            return true;
        }
        thread::sleep(AUTO_SPAWN_POLL);
    }
    false
}

/// A window that could not open Rusterm gives its claim up.
pub(crate) fn release_reopen(socket: &Path) {
    let _ = fs::remove_file(beside(socket, ".reopen"));
}

/// Of the windows that waited for one stop, only the first may open Rusterm.
pub(crate) fn claim_reopen(socket: &Path) -> bool {
    let path = beside(socket, ".reopen");
    let old = fs::symlink_metadata(&path).is_ok_and(|found| age(&found) > CLAIM);
    if old {
        let _ = fs::remove_file(&path);
    }
    // A claim that cannot be made for another reason shuts nobody out.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_or_else(|err| err.kind() != io::ErrorKind::AlreadyExists, |_| true)
}

/// The other end went away in the middle of a request.
fn closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
}

struct RpcConn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    /// The process at the other end, once it has said so. It stays the same
    /// for as long as the connection lasts.
    pid: Option<u32>,
}

impl RpcConn {
    fn connect(socket_path: &Path) -> io::Result<Self> {
        let stream = crate::peer::connect(socket_path)?;
        stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT))?;
        stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::with_capacity(READ_SIZE, stream),
            writer,
            pid: None,
        })
    }

    fn call(&mut self, req: &DaemonRequest) -> io::Result<DaemonResponse> {
        let mut payload = serde_json::to_vec(req)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        payload.push(b'\n');
        self.writer.write_all(&payload)?;
        self.writer.flush()?;

        let mut line = String::new();
        let count = self.reader.read_line(&mut line)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                concat!(crate::names::daemon!(), " closed RPC connection"),
            ));
        }
        let answer = req
            .read_answer(line.trim())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        // A greeting, whoever sends it, says who the connection is with.
        if let DaemonResponse::Hello(info) = &answer {
            self.pid = Some(info.daemon_pid);
        }
        Ok(answer)
    }
}

/// One of the requests of [`DaemonClient::ask_patiently`].
struct Turn<'a>(&'a (Mutex<usize>, Condvar));

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0 .0.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0 .1.notify_one();
    }
}

impl RpcConn {
    /// Learns which process is at the other end, if it is not known yet.
    fn greet(
        &mut self,
        ask: impl FnOnce(&mut Self, &DaemonRequest) -> io::Result<DaemonResponse>,
    ) -> io::Result<()> {
        if self.pid.is_none() {
            let hello = DaemonRequest::Hello {
                client_protocol: DAEMON_PROTOCOL_VERSION,
            };
            note_request(&hello);
            // One that refuses the greeting is not the one that took it when
            // the window began.
            if let DaemonResponse::Hello(info) = ask(self, &hello)? {
                self.pid = Some(info.daemon_pid);
            }
        }
        Ok(())
    }

    /// How long each read and each write may take. Both halves are one socket,
    /// so this is for both. macOS refuses it with "Invalid argument" when the
    /// other end is gone.
    fn set_limit(&self, limit: Duration) -> io::Result<()> {
        self.writer.set_read_timeout(Some(limit))?;
        self.writer.set_write_timeout(Some(limit))
    }

    /// [`Self::call`] without an end of its own: `stop` is asked now and then,
    /// with whether all of the request is sent. Before that, `rustermd` does
    /// not carry it out. The limit of the connection is [`LOOK_UP`].
    fn call_patiently(
        &mut self,
        req: &DaemonRequest,
        stop: &mut dyn FnMut(bool) -> bool,
    ) -> io::Result<DaemonResponse> {
        let mut payload = serde_json::to_vec(req)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        payload.push(b'\n');
        let mut go_on = |err: io::Error, sent: bool| match err.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                if stop(sent) {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            }
            _ => Err(err),
        };
        let mut left = payload.as_slice();
        while !left.is_empty() {
            match self.writer.write(left) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => left = &left[count..],
                Err(err) => go_on(err, false)?,
            }
        }
        // Bytes, because these stay when a wait ends in the middle of a line.
        let mut line = Vec::new();
        loop {
            match self.reader.read_until(b'\n', &mut line) {
                Ok(_) if line.last() == Some(&b'\n') => break,
                Ok(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(err) => go_on(err, true)?,
            }
        }
        match std::str::from_utf8(&line) {
            Ok(line) => req.read_answer(line),
            // Says where it is no text.
            Err(_) => serde_json::from_slice(&line),
        }
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

/// Handle to a background subscription reader thread. Dropping it closes the
/// subscription UDS stream cleanly without affecting any daemon sessions.
pub struct SubscriptionHandle {
    stream: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SubscriptionHandle {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// The requests that this thread has made, by their kind. The thread that
/// draws the window must not wait for rustermd, and the tests look here. A
/// release build keeps no list.
pub fn requests_of_this_thread() -> Vec<String> {
    REQUESTS.with_borrow(Clone::clone)
}

thread_local! {
    static REQUESTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn note_request(request: &DaemonRequest) {
    if cfg!(debug_assertions) {
        let op = serde_json::to_value(request)
            .ok()
            .and_then(|value| Some(value.get("op")?.as_str()?.to_owned()));
        REQUESTS.with_borrow_mut(|requests| requests.extend(op));
    }
}

/// What a request wants of an idle connection of [`DaemonClient::take_idle`].
#[derive(Clone, Copy)]
enum Want {
    /// It is of a tab: who answers must be known.
    Tab,
    Greeting,
    /// It greets by itself, and leaves a greeted connection for the tabs.
    Told,
    Other,
}

/// Thread-safe client connected to a `rustermd` PTY daemon over UDS.
pub struct DaemonClient {
    socket_path: PathBuf,
    /// The process id of the `rustermd` that alone gets the requests of a tab,
    /// or 0 for any. See [`Self::only`].
    only: AtomicU32,
    /// Connections that no request uses now. Each request has one for itself,
    /// so no thread waits for the answer to another.
    idle: Mutex<Vec<RpcConn>>,
    patient: (Mutex<usize>, Condvar),
    /// It was said in the log that this `rustermd` misses a request.
    unsupported_noted: AtomicBool,
    search_failure_noted: AtomicBool,
}

/// Structured outcome of a single `WriteHumanCommandSteps` RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HumanCommandWriteOutcome {
    Sent,
    /// Explicitly rejected before any step was written.
    RefusedZero(String),
}

impl DaemonClient {
    /// Connects to an existing `rustermd` at `socket_path` and validates the
    /// protocol version handshake.
    pub fn connect(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let conn = RpcConn::connect(&socket_path)?;
        let client = Self {
            socket_path,
            only: AtomicU32::new(0),
            patient: Default::default(),
            idle: Mutex::new(vec![conn]),
            unsupported_noted: AtomicBool::new(false),
            search_failure_noted: AtomicBool::new(false),
        };
        let hello = client.hello(DAEMON_PROTOCOL_VERSION)?;
        if hello.protocol_version != DAEMON_PROTOCOL_VERSION {
            return Err(io::Error::other(format!(
                "protocol version mismatch: client={DAEMON_PROTOCOL_VERSION}, daemon={}",
                hello.protocol_version
            )));
        }
        Ok(client)
    }

    /// Connects without the version handshake. Only for `daemon status` and
    /// `daemon stop`, whose messages are the same in every protocol, so that
    /// an upgraded CLI can still manage the previous daemon.
    pub fn connect_any_version(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let conn = RpcConn::connect(&socket_path)?;
        Ok(Self {
            socket_path,
            only: AtomicU32::new(0),
            patient: Default::default(),
            idle: Mutex::new(vec![conn]),
            unsupported_noted: AtomicBool::new(false),
            search_failure_noted: AtomicBool::new(false),
        })
    }

    /// Connects to `rustermd` at `socket_path`, spawning a detached background
    /// `rusterm daemon serve --socket <socket_path>` process if none is running.
    pub fn connect_or_spawn(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref();
        if still_ending(socket_path) {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, STILL_STOPPING));
        }
        match Self::connect(socket_path) {
            Ok(client) => return Ok(client),
            // It ended while it was asked, and nothing listens now.
            Err(e) if closed(&e) && UnixStream::connect(socket_path).is_err() => {}
            Err(e)
                if !matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Err(e)
            }
            Err(_) => {}
        }

        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("daemon")
            .arg("serve")
            .arg("--socket")
            .arg(socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid` is async-signal-safe and detaches `rustermd` into its
        // own session so GUI exit never signals the daemon.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let _child = cmd.spawn()?;

        let deadline = Instant::now() + AUTO_SPAWN_TIMEOUT;
        loop {
            match Self::connect(socket_path) {
                Ok(client) => return Ok(client),
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    thread::sleep(AUTO_SPAWN_POLL);
                }
            }
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// From now on a request of a tab ([`DaemonRequest::of_a_tab`]) goes only
    /// to the `rustermd` that is the process `pid`. A window says this of the
    /// one whose tabs it has (#378).
    pub(crate) fn only(&self, pid: u32) {
        self.only.store(pid, Ordering::Release);
    }

    /// Whether `pid` may have the tabs that the requests of this client name.
    fn has_the_tabs(&self, pid: u32) -> bool {
        let only = self.only.load(Ordering::Acquire);
        only == 0 || only == pid
    }

    /// Fails when `req` is of a tab and `conn` goes to another `rustermd` than
    /// [`Self::only`] says. Nothing of `req` is sent then. A connection stays
    /// with its process, so `ask` greets only on one that was not asked yet.
    fn check(
        &self,
        conn: &mut RpcConn,
        req: &DaemonRequest,
        ask: impl FnOnce(&mut RpcConn, &DaemonRequest) -> io::Result<DaemonResponse>,
    ) -> io::Result<()> {
        if self.only.load(Ordering::Acquire) == 0 || !req.of_a_tab() {
            return Ok(());
        }
        conn.greet(ask)?;
        if conn.pid.is_some_and(|pid| self.has_the_tabs(pid)) {
            Ok(())
        } else {
            // As when the one with the tabs is gone, which it is.
            Err(io::ErrorKind::NotConnected.into())
        }
    }

    fn request(&self, req: DaemonRequest) -> io::Result<DaemonResponse> {
        note_request(&req);
        let idle = self.take_idle(Self::want(&req));
        let first = match idle {
            Some(conn) => self.call_on(conn, &req),
            None => RpcConn::connect(&self.socket_path).and_then(|conn| self.call_on(conn, &req)),
        };
        let first_err = match first {
            Ok(resp) => return Ok(resp),
            Err(err) => err,
        };
        // The others are as old as the one that failed. A greeting that only
        // took too long says nothing of them; one that found the other end
        // gone does.
        if !matches!(req, DaemonRequest::Hello { .. }) || closed(&first_err) {
            self.idle().clear();
        }
        // Retry once on transient broken-pipe / reconnect, except for what
        // may have arrived the first time: Shutdown, a line for the shell
        // and a pipeline action. A greeting is not repeated either:
        // the window tries the whole connection again itself.
        if matches!(
            req,
            DaemonRequest::Hello { .. }
                | DaemonRequest::Shutdown
                | DaemonRequest::TypeAtPrompt { .. }
                | DaemonRequest::Pipeline { .. }
                | DaemonRequest::WriteCheckedSteps { .. }
                | DaemonRequest::WriteHumanCommandSteps { .. }
                | DaemonRequest::DeliverMessage { .. }
        ) {
            return Err(first_err);
        }
        match RpcConn::connect(&self.socket_path) {
            Ok(fresh) => self.call_on(fresh, &req),
            Err(_) => Err(first_err),
        }
    }

    /// An idle connection. One that was greeted is for a request that needs
    /// to know who answers, so that it waits for no greeting. The others take
    /// one that was not, or a greeted one while another of these stays. A
    /// greeting takes none that was greeted: those stay for the tabs. The one
    /// it takes may be as old as they are; when `rustermd` is gone it finds
    /// the end, and [`Self::request`] drops them all.
    fn take_idle(&self, want: Want) -> Option<RpcConn> {
        let mut idle = self.idle();
        if self.only.load(Ordering::Acquire) == 0 {
            return idle.pop();
        }
        let spare = idle.iter().filter(|conn| conn.pid.is_some()).count() > 1;
        let of = |greeted| idle.iter().rposition(|conn| conn.pid.is_some() == greeted);
        let at = match want {
            Want::Tab => of(true).or_else(|| of(false)),
            Want::Greeting => of(false),
            Want::Told => of(spare),
            Want::Other => of(false).or_else(|| of(true).filter(|_| spare)),
        };
        at.map(|at| idle.remove(at))
    }

    fn want(req: &DaemonRequest) -> Want {
        match req {
            DaemonRequest::Hello { .. } => Want::Greeting,
            req if req.of_a_tab() => Want::Tab,
            _ => Want::Other,
        }
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<RpcConn>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks on `conn` and keeps it for the next request. One that failed is
    /// closed: a late answer on it could be taken for the next one.
    fn call_on(&self, mut conn: RpcConn, req: &DaemonRequest) -> io::Result<DaemonResponse> {
        self.check(&mut conn, req, RpcConn::call)?;
        let resp = conn.call(req)?;
        self.keep(conn);
        Ok(resp)
    }

    fn keep(&self, conn: RpcConn) {
        let mut idle = self.idle();
        // Room for one that was greeted: the others cost no greeting to make.
        if idle.len() >= IDLE_CONNECTIONS && conn.pid.is_some() {
            if let Some(at) = idle.iter().position(|idle| idle.pid.is_none()) {
                idle.remove(at);
            }
        }
        if idle.len() < IDLE_CONNECTIONS {
            idle.push(conn);
        }
    }

    pub fn hello(&self, client_protocol: u32) -> io::Result<HelloInfo> {
        match self.request(DaemonRequest::Hello { client_protocol })? {
            DaemonResponse::Hello(info) => Ok(info),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected hello response: {other:?}"),
            )),
        }
    }

    pub(crate) fn pipeline(&self, request: crate::hive::Request) -> io::Result<serde_json::Value> {
        // A tab's identity means nothing to another instance's daemon.
        let owned = crate::is_tab_owner(&self.socket_path, crate::names::var!("TAB_PTY_SOCKET"));
        let origin = if owned && std::env::var_os(crate::names::var!("PROFILE_ID")).is_some() {
            Some(crate::profiles::Binding::from_env().map_err(io::Error::other)?)
        } else {
            None
        };
        let caller = if origin.is_some() {
            Some(
                std::env::var(crate::names::var!("SESSION_ID"))
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| io::Error::other("Missing pipeline caller"))?,
            )
        } else {
            None
        };
        self.pipeline_for(request, origin, caller)
    }

    pub(crate) fn pipeline_for(
        &self,
        request: crate::hive::Request,
        binding: Option<crate::profiles::Binding>,
        caller: Option<SessionId>,
    ) -> io::Result<serde_json::Value> {
        match self.request(DaemonRequest::Pipeline {
            caller,
            binding,
            request: Box::new(request),
        })? {
            DaemonResponse::Pipeline { value } => Ok(value),
            DaemonResponse::Error { message }
                if message.contains("unknown variant") && message.contains("pipeline") =>
            {
                Err(io::Error::other(concat!(
                    "This ",
                    crate::names::daemon!(),
                    " predates Hive. Save active sessions before restarting it, or use a separate ",
                    crate::names::var_prefix!(),
                    "PTY_SOCKET."
                )))
            }
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::other(concat!(
                "Unexpected Hive response. Update ",
                crate::names::daemon!(),
                "."
            ))),
        }
    }

    pub fn status(&self) -> io::Result<DaemonStatus> {
        match self.request(DaemonRequest::Status)? {
            DaemonResponse::Status(status) => Ok(status),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected status response: {other:?}"),
            )),
        }
    }

    pub fn save_layout(&self, layout: DaemonLayout) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::SaveLayout { layout })?)
    }

    /// Sends a value that replaces the one before, and waits however long it
    /// takes: with an end, an old value could still arrive after a newer one.
    /// Only the `rustermd` that is the process `pid` gets it. Another one at the
    /// same socket gets nothing, and that is no error.
    pub(crate) fn tell_only(&self, pid: u32, value: &DaemonRequest) -> io::Result<()> {
        let ask = || {
            let _turn = self.turn(&mut |_| false)?;
            let mut conn = self.patient_conn(Want::Told)?;
            conn.greet(|conn, hello| conn.call_patiently(hello, &mut |_| false))?;
            if conn.pid != Some(pid) {
                return Ok(());
            }
            note_request(value);
            let resp = conn.call_patiently(value, &mut |_| false)?;
            self.keep_patient(conn);
            expect_ok(resp)
        };
        match ask() {
            // The connection has ended at the other side too, so what
            // rustermd got of it is carried out by now.
            Err(error) if crate::window_transport::daemon_gone(&error) => ask(),
            told => told,
        }
    }

    /// [`Self::spawn_until`] with the time limit of other requests.
    pub fn spawn_session(&self, request: SpawnSessionRequest) -> io::Result<SessionInfo> {
        let end = Instant::now() + CLIENT_IO_TIMEOUT;
        self.spawn_until(request, &mut || Instant::now() >= end)
    }

    /// Starts the shell of a tab, and waits for it until `stop` says so. A
    /// request that may have arrived is not sent again: a second shell would
    /// run without a tab. When its answer is lost, the shell is looked up by
    /// the mark of this request, and only a shell that is not there is asked for
    /// once more. See [`Self::started`].
    pub fn spawn_until(
        &self,
        mut request: SpawnSessionRequest,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<SessionInfo> {
        let env = &mut request.options.env;
        let named = env.iter().rev().find(|(key, _)| key == tab_id::VARIABLE);
        let tab = named.and_then(|(_, id)| tab_id::normalized(id));
        let tab = tab.unwrap_or_else(|| {
            let id = tab_id::new();
            env.push((tab_id::VARIABLE.to_owned(), id.clone()));
            id
        });
        let asked = tab_id::new();
        request.asked = Some(asked.clone());
        let request = DaemonRequest::SpawnSession { request };
        let mut ask = || match self.ask_patiently(&request, &mut |_| stop())? {
            DaemonResponse::SessionSpawned { session } => Ok(session),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected spawn response: {other:?}"),
            )),
        };
        let mut lost = false;
        loop {
            let error = match ask() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => io::Error::new(
                    io::ErrorKind::TimedOut,
                    concat!(crate::names::daemon!(), " did not answer in time"),
                ),
                Err(error) if crate::window_transport::daemon_gone(&error) => io::Error::new(
                    error.kind(),
                    format!("the connection to {DAEMON} ended: {error}"),
                ),
                answer => return answer,
            };
            // The others are as old as the one that failed.
            self.idle().clear();
            // A connection that ended has ended at the other side too, so a
            // shell that rustermd was asked for is in the list by now.
            let status = self.status_within(LIST).ok();
            let Some(status) = status.filter(|status| self.has_the_tabs(status.daemon_pid)) else {
                return Err(error);
            };
            // Without an answer to which terminal it is, none is taken and the
            // request is not sent again.
            match self.started(status, &asked, &tab) {
                Ok(Some(session)) => return Ok(session),
                Ok(None) => {}
                Err(_) => return Err(error),
            }
            if lost || error.kind() == io::ErrorKind::TimedOut {
                return Err(error);
            }
            lost = true;
        }
    }

    /// The terminal that the request `asked` started for the tab `tab`, if it
    /// is in `status`. More than one terminal can have been started with a tab
    /// id, and another tab can show one of them (#291). A `rustermd` from
    /// before the mark knows no `StartedBy`: there a terminal is taken by the
    /// tab id, and never one that a tab of its layout has.
    fn started(
        &self,
        status: DaemonStatus,
        asked: &str,
        tab: &str,
    ) -> io::Result<Option<SessionInfo>> {
        let marked = self.started_within(asked, LIST)?;
        let layout = status.layout.iter().flat_map(|layout| &layout.workspaces);
        let shown: Vec<SessionId> = layout
            .flat_map(|w| &w.tabs)
            .filter_map(|t| t.live)
            .collect();
        let is_it = |s: &SessionInfo| match marked {
            Some(id) => Some(s.id) == id,
            None => s.tab_id.as_deref() == Some(tab) && !shown.contains(&s.id),
        };
        let mut newest_first = status.sessions.into_iter().rev();
        Ok(newest_first.find(|s| s.exit.is_none() && is_it(s)))
    }

    /// The number of the terminal that the request `asked` started, if it
    /// started one. `None` when `rustermd` is from before the mark, which it
    /// says by refusing the question.
    fn started_within(
        &self,
        asked: &str,
        limit: Duration,
    ) -> io::Result<Option<Option<SessionId>>> {
        let request = DaemonRequest::StartedBy {
            asked: asked.to_owned(),
        };
        note_request(&request);
        let mut conn = RpcConn::connect(&self.socket_path)?;
        conn.set_limit(limit)?;
        match conn.call(&request)? {
            DaemonResponse::StartedBy { id } => Ok(Some(id)),
            DaemonResponse::Error { message } if message.starts_with("invalid request") => Ok(None),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub fn write_user(&self, id: SessionId, bytes: &[u8]) -> io::Result<()> {
        expect_ok(self.request(Self::write_request(id, bytes))?)
    }

    pub(crate) fn write_request(id: SessionId, bytes: &[u8]) -> DaemonRequest {
        DaemonRequest::WriteUser {
            id,
            bytes_b64: BASE64.encode(bytes),
        }
    }

    /// Asks once and waits however long it takes, until `stop` says so. That
    /// hears whether the request is sent. It is not sent again, whatever happens.
    /// At most [`PATIENT`] of these are on their way: each has a connection,
    /// and the app may have few files.
    pub(crate) fn ask_patiently(
        &self,
        req: &DaemonRequest,
        stop: &mut dyn FnMut(bool) -> bool,
    ) -> io::Result<DaemonResponse> {
        note_request(req);
        let _turn = self.turn(stop)?;
        let mut conn = self.patient_conn(Self::want(req))?;
        self.check(&mut conn, req, |conn, hello| {
            conn.call_patiently(hello, &mut |_| stop(false))
        })?;
        let resp = conn.call_patiently(req, stop)?;
        self.keep_patient(conn);
        match resp {
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            resp => Ok(resp),
        }
    }

    /// The answer counts, whatever becomes of its connection.
    fn keep_patient(&self, conn: RpcConn) {
        if conn.set_limit(CLIENT_IO_TIMEOUT).is_ok() {
            self.keep(conn);
        }
    }

    /// A connection for [`RpcConn::call_patiently`]. An idle one whose other
    /// end is gone is dropped: nothing was sent on it.
    fn patient_conn(&self, want: Want) -> io::Result<RpcConn> {
        loop {
            let idle = self.take_idle(want);
            let Some(conn) = idle else {
                break;
            };
            if conn.set_limit(LOOK_UP).is_ok() {
                return Ok(conn);
            }
        }
        let conn = RpcConn::connect(&self.socket_path)?;
        conn.set_limit(LOOK_UP)
            .map_err(|error| io::Error::new(io::ErrorKind::NotConnected, error))?;
        Ok(conn)
    }

    /// Asks for the status once, on a connection of its own, and waits at most
    /// `limit` for it.
    pub(crate) fn status_within(&self, limit: Duration) -> io::Result<DaemonStatus> {
        note_request(&DaemonRequest::Status);
        let mut conn = RpcConn::connect(&self.socket_path)?;
        conn.set_limit(limit)?;
        match conn.call(&DaemonRequest::Status)? {
            DaemonResponse::Status(status) => {
                // It says who answered it, so the connection is as good as one
                // that was greeted, and a start has two of them.
                conn.pid = Some(status.daemon_pid);
                self.keep_patient(conn);
                Ok(status)
            }
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn turn(&self, stop: &mut dyn FnMut(bool) -> bool) -> io::Result<Turn<'_>> {
        let mut taken = self
            .patient
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while *taken >= PATIENT {
            if stop(false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let wait = self.patient.1.wait_timeout(taken, LOOK_UP);
            taken = wait.unwrap_or_else(PoisonError::into_inner).0;
        }
        *taken += 1;
        Ok(Turn(&self.patient))
    }

    pub fn write_checked_steps(
        &self,
        id: SessionId,
        steps: &[(Duration, Vec<u8>)],
    ) -> io::Result<()> {
        let encoded = steps
            .iter()
            .map(|(pause, bytes)| {
                (
                    pause.as_millis().min(u64::MAX as u128) as u64,
                    BASE64.encode(bytes),
                )
            })
            .collect();
        expect_ok(self.request(DaemonRequest::WriteCheckedSteps { id, steps: encoded })?)
    }

    pub(crate) fn write_human_command_steps(
        &self,
        id: SessionId,
        steps: &[(Duration, Vec<u8>)],
    ) -> io::Result<HumanCommandWriteOutcome> {
        let encoded = steps
            .iter()
            .map(|(pause, bytes)| {
                (
                    pause.as_millis().min(u64::MAX as u128) as u64,
                    BASE64.encode(bytes),
                )
            })
            .collect();
        match self.request(DaemonRequest::WriteHumanCommandSteps { id, steps: encoded })? {
            DaemonResponse::Ok => Ok(HumanCommandWriteOutcome::Sent),
            DaemonResponse::Error { message } => Ok(HumanCommandWriteOutcome::RefusedZero(message)),
            DaemonResponse::HumanCommandPartialError { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected write_human_command_steps response: {other:?}"),
            )),
        }
    }

    pub fn deliver_message(
        &self,
        id: SessionId,
        message: &Message,
    ) -> io::Result<crate::daemon::DeliveryReply> {
        self.deliver_message_checked(id, message, None)
    }

    pub fn deliver_message_checked(
        &self,
        id: SessionId,
        message: &Message,
        expected_user_input_seq: Option<u64>,
    ) -> io::Result<crate::daemon::DeliveryReply> {
        let whom = match message.whom {
            crate::deliver::For::Anyone => crate::daemon::DeliveryFor::Anyone,
            crate::deliver::For::Claude => crate::daemon::DeliveryFor::Claude,
            crate::deliver::For::ClaudeKeys { enter } => {
                crate::daemon::DeliveryFor::ClaudeKeys { enter }
            }
        };
        let came_age_ms = Some(
            Instant::now()
                .saturating_duration_since(message.came)
                .as_millis()
                .min(u64::MAX as u128) as u64,
        );
        let req = DaemonRequest::DeliverMessage {
            id,
            text: message.text.clone(),
            paste: message.paste,
            whom,
            met: message.met.get().cloned(),
            require_auth: true,
            came_age_ms,
            expected_user_input_seq,
        };
        // Dedicated non-pooled connection so no other request can interleave
        // or misread the single-use DeliveryReady -> DeliveryDecision exchange.
        note_request(&req);
        let mut conn = RpcConn::connect(&self.socket_path)?;
        conn.set_limit(CLIENT_IO_TIMEOUT)?;
        self.check(&mut conn, &req, RpcConn::call)?;
        match conn.call(&req)? {
            DaemonResponse::Delivery(reply) => Ok(reply),
            DaemonResponse::DeliveryReady => {
                // Authorize exactly once against the original Call::begin().
                let proceed = message.call.begin();
                match conn.call(&DaemonRequest::DeliveryDecision { proceed })? {
                    DaemonResponse::Delivery(reply) => Ok(reply),
                    DaemonResponse::Error { message } => Err(io::Error::other(message)),
                    other => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected delivery final response: {other:?}"),
                    )),
                }
            }
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected delivery response: {other:?}"),
            )),
        }
    }

    pub fn send_control_input(&self, id: SessionId, text: &str, submit: bool) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::SendControlInput {
            id,
            text: text.to_owned(),
            submit,
        })?)
    }

    pub fn resize(
        &self,
        id: SessionId,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
    ) -> io::Result<bool> {
        match self.request(DaemonRequest::Resize {
            id,
            cols,
            rows,
            cell_w,
            cell_h,
        })? {
            DaemonResponse::Resize { changed } => Ok(changed),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected resize response: {other:?}"),
            )),
        }
    }

    pub fn scroll(&self, id: SessionId, delta_lines: i32) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::Scroll { id, delta_lines })?)
    }

    pub fn scroll_to_bottom(&self, id: SessionId) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::ScrollToBottom { id })?)
    }

    pub fn snapshot(&self, id: SessionId) -> io::Result<Snapshot> {
        match self.request(DaemonRequest::screen_of(id))? {
            DaemonResponse::Snapshot { snapshot } => Ok(snapshot),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected snapshot response: {other:?}"),
            )),
        }
    }

    pub fn tail_lines(&self, id: SessionId, max_lines: usize) -> io::Result<Vec<String>> {
        match self.request(DaemonRequest::TailLines { id, max_lines })? {
            DaemonResponse::TailLines { lines } => Ok(lines),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected tail_lines response: {other:?}"),
            )),
        }
    }

    pub fn text_between(
        &self,
        id: SessionId,
        start: Position,
        end: Position,
    ) -> io::Result<String> {
        match self.request(DaemonRequest::TextBetween { id, start, end })? {
            DaemonResponse::Text { text } => Ok(text),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected text_between response: {other:?}"),
            )),
        }
    }

    /// Whether the shell of the session shows an empty prompt. A daemon of
    /// an older version does not know the question.
    pub fn prompt(&self, id: SessionId) -> io::Result<Prompt> {
        expect_prompt(self.request(DaemonRequest::PromptState { id })?)
    }

    /// [`crate::terminal::Terminal::type_at_prompt`] in the daemon. It is
    /// sent once.
    pub fn type_at_prompt(&self, id: SessionId, line: &str) -> io::Result<Prompt> {
        expect_prompt(self.request(DaemonRequest::TypeAtPrompt {
            id,
            line: line.to_owned(),
        })?)
    }

    pub fn program_status(&self, id: SessionId) -> io::Result<ProgramStatusReply> {
        match self.request(DaemonRequest::ProgramStatus { id })? {
            DaemonResponse::ProgramStatus(reply) => Ok(reply),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected program_status response: {other:?}"),
            )),
        }
    }

    pub fn acknowledge_status(&self, id: SessionId) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::AcknowledgeStatus { id })?)
    }

    /// [`crate::terminal::Terminal::search`] in the daemon, on a connection
    /// of its own, so that a long search holds up no other request. A daemon
    /// that does not know the request finds nothing.
    pub fn search(&self, id: SessionId, query: &str) -> io::Result<Vec<SearchMatch>> {
        let request = DaemonRequest::Search {
            id,
            query: query.to_owned(),
        };
        let mut conn = RpcConn::connect(&self.socket_path)?;
        self.check(&mut conn, &request, RpcConn::call)?;
        match conn.call(&request)? {
            DaemonResponse::Matches { matches } => Ok(matches),
            DaemonResponse::Error { message } if message.starts_with("invalid request") => {
                self.note_unsupported();
                Ok(Vec::new())
            }
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected search response: {other:?}"),
            )),
        }
    }

    /// [`crate::terminal::Terminal::scroll_to_match`] in the daemon. `None`
    /// also when the daemon does not know the request.
    pub fn scroll_to_match(
        &self,
        id: SessionId,
        query: &str,
        found: SearchMatch,
    ) -> io::Result<Option<SearchMatch>> {
        let request = DaemonRequest::ScrollToMatch {
            id,
            query: query.to_owned(),
            found,
        };
        match self.request(request)? {
            DaemonResponse::Found { found } => Ok(found),
            DaemonResponse::Error { message } if message.starts_with("invalid request") => {
                self.note_unsupported();
                Ok(None)
            }
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected scroll response: {other:?}"),
            )),
        }
    }

    /// False when the daemon does not know the request.
    pub fn clear_scrollback(&self, id: SessionId) -> io::Result<bool> {
        self.optional(DaemonRequest::ClearScrollback { id })
    }

    /// A request that an earlier `rustermd` of this protocol does not have.
    fn optional(&self, request: DaemonRequest) -> io::Result<bool> {
        match self.request(request)? {
            DaemonResponse::Error { message } if message.starts_with("invalid request") => {
                self.note_unsupported();
                Ok(false)
            }
            response => expect_ok(response).map(|()| true),
        }
    }

    /// Writes to the log once for each connection. True when it wrote.
    fn note_search_failure(&self, error: &io::Error) -> bool {
        let first = !self.search_failure_noted.swap(true, Ordering::Relaxed);
        if first {
            eprintln!("{CLI}: a search in {DAEMON} failed: {error}");
        }
        first
    }

    /// Writes to the log once for each connection. True when it wrote.
    fn note_unsupported(&self) -> bool {
        let first = !self.unsupported_noted.swap(true, Ordering::Relaxed);
        if first {
            eprintln!("{CLI}: this {DAEMON} cannot search or clear the scrollback");
        }
        first
    }

    pub fn close_session(&self, id: SessionId) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::CloseSession { id })?)
    }

    pub fn telemetry_snapshot(&self) -> io::Result<Option<TelemetrySnapshot>> {
        match self.request(DaemonRequest::TelemetrySnapshot)? {
            DaemonResponse::Telemetry { snapshot } => Ok(snapshot),
            DaemonResponse::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected telemetry response: {other:?}"),
            )),
        }
    }

    pub fn set_telemetry_open(&self, open: bool) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::TelemetrySetOpen { open })?)
    }

    pub fn set_gate(&self, limit: usize) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::TelemetrySetGate { limit })?)
    }

    pub fn set_debug(&self, session_id: &str, enabled: bool) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::TelemetrySetDebug {
            session_id: session_id.to_owned(),
            enabled,
        })?)
    }

    pub fn reset_stats(&self) -> io::Result<()> {
        expect_ok(self.request(DaemonRequest::TelemetryReset)?)
    }

    pub fn set_auto_nudge(
        &self,
        global: Option<bool>,
        sessions: Vec<(SessionId, bool)>,
    ) -> io::Result<()> {
        let judge = Default::default();
        expect_ok(self.request(DaemonRequest::SetAutoNudge {
            global,
            sessions,
            judge,
            asking: Vec::new(),
        })?)
    }

    /// Requests a full daemon shutdown: terminates all session process groups
    /// and removes the UDS socket.
    pub fn shutdown(&self) -> io::Result<()> {
        self.send_shutdown(false, || {})
    }

    /// The stop of a window, which calls `sent` when the request goes out.
    /// None is sent to a daemon that does not answer: the user may then keep
    /// the tabs, and a stop that waits there would end them later.
    pub(crate) fn shutdown_noting(&self, sent: impl FnOnce()) -> io::Result<()> {
        self.send_shutdown(true, sent)
    }

    fn send_shutdown(&self, only_answering: bool, sent: impl FnOnce()) -> io::Result<()> {
        note_request(&DaemonRequest::Shutdown);
        // Asked first, because a rustermd that stops answers nothing. It has
        // its own connection, so a late answer cannot be taken for the ack.
        let status = RpcConn::connect(&self.socket_path)
            .and_then(|mut conn| conn.call(&DaemonRequest::Status));
        let ends = match status {
            Ok(DaemonResponse::Status(status)) => to_end(&status),
            // It does not answer.
            Err(err)
                if only_answering
                    && matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                return Err(err)
            }
            _ => Record::default(),
        };
        // Written before the request, so that a window that starts now sees it.
        if let Err(err) = write_record(&self.socket_path, &ends) {
            eprintln!("{CLI}: the stop of {DAEMON} is not recorded: {err}");
        }
        sent();
        // A request without an answer may have arrived; a refused one did not
        // stop anything.
        let refused = match self.request(DaemonRequest::Shutdown)? {
            DaemonResponse::ShutdownAck | DaemonResponse::Ok => return Ok(()),
            DaemonResponse::Error { message } => io::Error::other(message),
            other => io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected shutdown response: {other:?}"),
            ),
        };
        let _ = fs::remove_file(record_path(&self.socket_path));
        Err(refused)
    }

    /// Opens a dedicated subscription stream that pushes coalesced wake and
    /// telemetry events from `rustermd` to `on_push`.
    pub fn subscribe(
        &self,
        on_push: impl Fn(DaemonPush) + Send + 'static,
    ) -> io::Result<SubscriptionHandle> {
        let mut subscription = self.open_subscription()?;
        let stream = subscription.stream()?;
        let handle = thread::Builder::new()
            .name("rustermd-sub".into())
            .spawn(move || {
                subscription.hear(&on_push);
            })?;
        Ok(SubscriptionHandle {
            stream,
            thread: Some(handle),
        })
    }

    pub(crate) fn open_subscription(&self) -> io::Result<Subscription> {
        self.open_subscription_within(CLIENT_IO_TIMEOUT)
    }

    /// `limit` is for all of the "ok". What comes after it has none.
    pub(crate) fn open_subscription_within(&self, limit: Duration) -> io::Result<Subscription> {
        note_request(&DaemonRequest::Subscribe);
        let end = Instant::now() + limit;
        let mut stream = crate::peer::connect(&self.socket_path)?;
        stream.set_read_timeout(Some(limit))?;
        stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;
        let mut payload = serde_json::to_vec(&DaemonRequest::Subscribe)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        payload.push(b'\n');
        stream.write_all(&payload)?;

        let mut reader = BufReader::new(stream);
        let mut ack = Vec::new();
        while ack.last() != Some(&b'\n') {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // macOS refuses this when the other end is gone. Then no read
            // waits, and what has arrived is still there.
            let _ = reader.get_ref().set_read_timeout(Some(left));
            let found = match reader.fill_buf() {
                Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(found) => found,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            let line = found.iter().position(|&byte| byte == b'\n');
            let count = line.map_or(found.len(), |at| at + 1);
            ack.extend_from_slice(&found[..count]);
            reader.consume(count);
        }
        let _ = reader.get_ref().set_read_timeout(None);
        let resp: DaemonResponse = serde_json::from_slice(&ack)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        expect_ok(resp)?;

        Ok(Subscription { reader })
    }
}

/// The messages of `rustermd`, on a connection of their own.
pub(crate) struct Subscription {
    reader: BufReader<UnixStream>,
}

impl Subscription {
    /// Its connection, to end it from another thread.
    pub(crate) fn stream(&self) -> io::Result<UnixStream> {
        self.reader.get_ref().try_clone()
    }

    /// Hands on each message until the connection ends. True when `rustermd`
    /// said that it ends itself.
    pub(crate) fn hear(&mut self, on_push: &dyn Fn(DaemonPush)) -> bool {
        let mut line = String::new();
        loop {
            line.clear();
            if !self
                .reader
                .read_line(&mut line)
                .is_ok_and(|count| count > 0)
            {
                return false;
            }
            if let Ok(push) = serde_json::from_str::<DaemonPush>(line.trim()) {
                let ends = matches!(push, DaemonPush::Shutdown);
                on_push(push);
                if ends {
                    return true;
                }
            }
        }
    }
}

fn expect_ok(resp: DaemonResponse) -> io::Result<()> {
    match resp {
        DaemonResponse::Ok => Ok(()),
        DaemonResponse::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected daemon response: {other:?}"),
        )),
    }
}

fn expect_prompt(response: DaemonResponse) -> io::Result<Prompt> {
    match response {
        DaemonResponse::Prompt { prompt } => Ok(prompt),
        DaemonResponse::Error { message } if message.starts_with("invalid request") => {
            Ok(Prompt::Unsupported)
        }
        DaemonResponse::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected prompt response: {other:?}"),
        )),
    }
}

/// A blank screen, for a tab that was never read. It has its cells: the window
/// draws it like any other.
fn empty_snapshot() -> Snapshot {
    let size = Size {
        columns: 80,
        rows: 24,
    };
    let blank = Cell {
        character: ' ',
        extra: None,
        foreground: Color::Default,
        background: Color::Default,
        flags: CellFlags::default(),
    };
    let count = usize::from(size.columns) * usize::from(size.rows);
    Snapshot {
        size,
        cells: vec![blank; count].into(),
        cursor: None,
        cursor_cell: None,
        title: None,
        bells: 0,
        alternate_screen: false,
        alternate_scroll: false,
        bracketed_paste: false,
        application_cursor: false,
        mouse_mode: MouseMode::None,
        sgr_mouse: false,
        keyboard_flags: KeyboardFlags::NONE,
        history: 0,
        scroll_offset: 0,
        exit: None,
        links: Vec::new(),
        above: Default::default(),
        above_cut: false,
        below: Default::default(),
    }
}

/// [`SessionTransport`] backed by a remote `rustermd` daemon over UDS.
///
/// Dropping this handle detaches cleanly without sending `SIGHUP` or closing
/// the remote session.
pub struct DaemonSessionTransport {
    client: Arc<DaemonClient>,
    id: SessionId,
    cached_snapshot: Mutex<Arc<Snapshot>>,
    cached_pid: Mutex<Option<u32>>,
    searches: Arc<Mutex<Searches>>,
}

/// The searches of one tab: one is on its way, and the newest of those that
/// came since waits.
#[derive(Default)]
struct Searches {
    next: Option<(String, SearchDone)>,
    running: bool,
}

/// Asks the daemon until no query waits.
fn run_searches(client: &DaemonClient, id: SessionId, searches: &Mutex<Searches>) {
    loop {
        let (query, done) = {
            let mut searches = searches.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(next) = searches.next.take() else {
                searches.running = false;
                return;
            };
            next
        };
        let found = client.search(id, &query);
        if let Err(error) = &found {
            client.note_search_failure(error);
        }
        done(found.ok());
    }
}

impl DaemonSessionTransport {
    pub fn new(client: Arc<DaemonClient>, id: SessionId) -> Self {
        let initial = client.snapshot(id).unwrap_or_else(|_| empty_snapshot());
        let initial_pid = client.program_status(id).ok().and_then(|r| r.pid);
        Self {
            client,
            id,
            cached_snapshot: Mutex::new(Arc::new(initial)),
            cached_pid: Mutex::new(initial_pid),
            searches: Arc::default(),
        }
    }

    /// A tab about which nothing is asked yet.
    pub(crate) fn unread(client: Arc<DaemonClient>, id: SessionId, pid: Option<u32>) -> Self {
        Self {
            client,
            id,
            cached_snapshot: Mutex::new(Arc::new(empty_snapshot())),
            cached_pid: Mutex::new(pid),
            searches: Arc::default(),
        }
    }

    /// The screen of the last [`SessionTransport::snapshot`].
    pub(crate) fn last_screen(&self) -> Arc<Snapshot> {
        let cached = self.cached_snapshot.lock();
        Arc::clone(&cached.unwrap_or_else(PoisonError::into_inner))
    }

    pub fn session_id(&self) -> SessionId {
        self.id
    }
}

impl SessionTransport for DaemonSessionTransport {
    fn prompt(&self) -> Prompt {
        self.client.prompt(self.id).unwrap_or(Prompt::Unsure)
    }

    fn type_at_prompt(&self, line: &str) -> io::Result<Prompt> {
        self.client.type_at_prompt(self.id, line)
    }

    fn write_user(&self, bytes: &[u8]) -> io::Result<()> {
        self.client.write_user(self.id, bytes)
    }

    fn send_control_input(&self, text: &str, submit: bool) -> io::Result<()> {
        self.client.send_control_input(self.id, text, submit)
    }

    fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()> {
        let _ = self.client.resize(self.id, cols, rows, cell_w, cell_h)?;
        Ok(())
    }

    fn scroll(&self, delta_lines: i32) {
        let _ = self.client.scroll(self.id, delta_lines);
    }

    fn scroll_to_bottom(&self) {
        let _ = self.client.scroll_to_bottom(self.id);
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        let mut cached = self
            .cached_snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Ok(fresh) = self.client.snapshot(self.id) {
            if **cached != fresh {
                *cached = Arc::new(fresh);
            }
        }
        Arc::clone(&cached)
    }

    fn fresh_snapshot(&self) -> io::Result<Arc<Snapshot>> {
        self.client.snapshot(self.id).map(Arc::new)
    }

    fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        self.client
            .tail_lines(self.id, max_lines)
            .unwrap_or_default()
    }

    fn text_between(&self, start: Position, end: Position) -> String {
        self.client
            .text_between(self.id, start, end)
            .unwrap_or_default()
    }

    fn copy_between(&self, start: Position, end: Position, done: CopyDone) {
        done(self.client.text_between(self.id, start, end).ok());
    }

    fn program_status(&self) -> (Option<ExitStatus>, Option<ProgramStatus>) {
        self.client
            .program_status(self.id)
            .map(|r| (r.exit, r.status))
            .unwrap_or((None, None))
    }

    fn acknowledge_status(&self) {
        let _ = self.client.acknowledge_status(self.id);
    }

    fn pid(&self) -> Option<u32> {
        let mut cached = self
            .cached_pid
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pid) = *cached {
            return Some(pid);
        }
        let pid = self.client.program_status(self.id).ok().and_then(|r| r.pid);
        *cached = pid;
        pid
    }

    fn terminate(&self) {
        let _ = self.client.close_session(self.id);
    }

    fn user_input_seq(&self) -> u64 {
        self.client
            .program_status(self.id)
            .map(|r| r.user_input_seq)
            .unwrap_or(0)
    }

    fn wait(&self) {
        // The daemon owns the program and ends it.
    }

    fn search(&self, query: &str, done: SearchDone) {
        let mut searches = self.searches.lock().unwrap_or_else(PoisonError::into_inner);
        searches.next = Some((query.to_owned(), done));
        if searches.running {
            return;
        }
        let client = Arc::clone(&self.client);
        let shared = Arc::clone(&self.searches);
        let id = self.id;
        searches.running = thread::Builder::new()
            .name("rusterm-search".into())
            .spawn(move || run_searches(&client, id, &shared))
            .is_ok();
    }

    fn scroll_to_match(&self, query: &str, found: SearchMatch) -> Option<SearchMatch> {
        self.client
            .scroll_to_match(self.id, query, found)
            .ok()
            .flatten()
    }

    fn clear_scrollback(&self) -> bool {
        self.client.clear_scrollback(self.id).unwrap_or(false)
    }

    fn follow_match(&self, query: &str, found: SearchMatch, done: FollowDone) {
        done(self.scroll_to_match(query, found));
    }

    fn clear_later(&self, done: ClearDone) {
        done(self.clear_scrollback());
    }

    fn write_checked(&self, _size: usize, make: MakeSteps, done: SentDone) -> io::Result<()> {
        let screen = Arc::new(self.client.snapshot(self.id)?);
        let state = self.client.program_status(self.id)?;
        let scrolled = screen.scroll_offset > 0;
        let steps = make(&Now {
            screen,
            exit: state.exit,
            status: state.status,
            typed: state.user_input_seq,
        });
        let typed = !steps.is_empty();
        let written = steps.into_iter().try_for_each(|(pause, bytes)| {
            thread::sleep(pause);
            self.write_user(&bytes)
        });
        if typed && scrolled {
            self.scroll_to_bottom();
        }
        done(typed && written.is_ok());
        written
    }

    fn write_human_command_checked(
        &self,
        _size: usize,
        make: MakeSteps,
        done: SentDone,
    ) -> io::Result<()> {
        let screen = match self.client.snapshot(self.id) {
            Ok(screen) => Arc::new(screen),
            Err(err) => {
                done(false);
                return Err(err);
            }
        };
        let state = match self.client.program_status(self.id) {
            Ok(state) => state,
            Err(err) => {
                done(false);
                return Err(err);
            }
        };
        let scrolled = screen.scroll_offset > 0;
        let steps = make(&Now {
            screen,
            exit: state.exit,
            status: state.status,
            typed: state.user_input_seq,
        });
        if steps.is_empty() {
            done(false);
            return Ok(());
        }
        let info = match self.client.hello(DAEMON_PROTOCOL_VERSION) {
            Ok(info) => info,
            Err(err) => {
                done(false);
                return Err(err);
            }
        };
        if !info.supports_human_command_steps {
            done(false);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "daemon does not support WriteHumanCommandSteps",
            ));
        }
        let result = match self.client.write_human_command_steps(self.id, &steps) {
            Ok(HumanCommandWriteOutcome::Sent) => Ok(()),
            Ok(HumanCommandWriteOutcome::RefusedZero(message)) => Err(io::Error::other(message)),
            Err(err) => Err(err),
        };
        if result.is_ok() && scrolled {
            self.scroll_to_bottom();
        }
        done(result.is_ok());
        result
    }

    fn deliver(&self, message: Message) -> Answer {
        let info = match self.client.hello(DAEMON_PROTOCOL_VERSION) {
            Ok(info) => info,
            // Never treat I/O, disconnect, or protocol errors as an older daemon.
            Err(_) => {
                return Answer::Not {
                    why: crate::deliver::Why::NoAnswer,
                    stashed: false,
                };
            }
        };
        match (info.supports_atomic_delivery, info.supports_delivery_auth) {
            (true, true) => match self.client.deliver_message(self.id, &message) {
                Ok(reply) => answer_from_delivery_reply(reply),
                Err(_) => Answer::Not {
                    why: crate::deliver::Why::Unknown,
                    stashed: false,
                },
            },
            (false, false) => {
                // Legacy daemon without `supports_atomic_delivery` or
                // `supports_delivery_auth`: keep old `msg` path.
                let mut tab = Direct {
                    to: self,
                    half_written: false,
                };
                try_now(&mut tab, &message)
            }
            // Mixed/incompatible daemon version (e.g. atomic true without explicit
            // auth capability): fail closed — never send `require_auth: true`
            // blindly and never fall back to unauthenticated writes.
            _ => Answer::Not {
                why: crate::deliver::Why::NoAnswer,
                stashed: false,
            },
        }
    }

    fn hold_input(&self, until: Hold) {
        until(&|| false);
    }

    fn drop_input(&self) {}

    fn flush(&self, _end: Instant) -> bool {
        true
    }

    /// Rebuilds the line from the screen that is shown, so a `rustermd` that
    /// is already running needs no new request. `None` for a line that is
    /// not in view.
    fn logical_line(&self, line: usize) -> Option<LogicalLine> {
        let snapshot = self.last_screen();
        line_with(
            &snapshot,
            line,
            |top| self.text_above(&snapshot, top),
            |below, total| self.text_below(&snapshot, below, total),
        )
    }

    fn set_shown(&self, _shown: bool) {}

    fn sync_state(&self) -> io::Result<()> {
        Ok(())
    }

    fn is_current(&self) -> bool {
        true
    }
}

/// Shared conversion from [`crate::daemon::DeliveryReply`] back to
/// [`Answer`], preserving draft outcome, busy state, stashed flag, and `Why`.
pub(crate) fn answer_from_delivery_reply(reply: crate::daemon::DeliveryReply) -> Answer {
    use crate::deliver::{Draft, Why};

    if reply.sent {
        let draft = match reply.draft.as_deref() {
            Some("restored") => Draft::Restored,
            Some("stashed") => Draft::Stashed,
            Some("unknown") => Draft::Unknown,
            _ => Draft::None,
        };
        return Answer::Sent(draft);
    }
    if reply.busy {
        return Answer::Not {
            why: Why::Slow,
            stashed: reply.stashed,
        };
    }
    let why = match reply.reason.as_deref() {
        Some("Question") => Why::Question,
        Some("TwoDrafts") => Why::TwoDrafts,
        Some("ShellMode") => Why::ShellMode,
        Some("NoBox") => Why::NoBox,
        Some("HalfWritten") => Why::HalfWritten,
        Some("Menu") => Why::Menu,
        Some("Typing") => Why::Typing,
        Some("NotDrawn") => Why::NotDrawn,
        Some("Full") => Why::Full,
        Some("HasDraft") => Why::HasDraft,
        Some("DraftThere") => Why::DraftThere,
        Some("NotShown") => Why::NotShown,
        Some("NotRead") => Why::NotRead,
        Some("NotReady") => Why::NotReady,
        Some("QuestionCame") => Why::QuestionCame,
        Some("QuestionBehind") => Why::QuestionBehind,
        Some("ShellBehind") => Why::ShellBehind,
        Some("MenuBehind") => Why::MenuBehind,
        Some("NotReported(Claude)") => Why::NotReported(crate::Program::Claude),
        Some("NotReported(Codex)") => Why::NotReported(crate::Program::Codex),
        Some("NotReported(Agy)") => Why::NotReported(crate::Program::Agy),
        Some("UnknownJob") => Why::UnknownJob,
        Some("CommandLines") => Why::CommandLines,
        Some("OtherInput") => Why::OtherInput,
        Some("TypedBehind") => Why::TypedBehind,
        Some("StillThere") => Why::StillThere,
        Some("Ended") => Why::Ended,
        Some("EndedTyped") => Why::EndedTyped,
        Some("EndedBlank") => Why::EndedBlank,
        Some("Gone") => Why::Gone,
        Some("Unknown") => Why::Unknown,
        Some("Slow") => Why::Slow,
        Some("NoText") => Why::NoText,
        Some("NoStash") => Why::NoStash,
        Some("TakesNothing") => Why::TakesNothing,
        Some("KeepsBlank") => Why::KeepsBlank,
        Some("LostFirst") => Why::LostFirst,
        Some("QuestionFirst") => Why::QuestionFirst,
        Some("OtherFirst") => Why::OtherFirst,
        _ => Why::NoAnswer,
    };
    Answer::Not {
        why,
        stashed: reply.stashed,
    }
}

/// The line of a screen, as [`SessionTransport::logical_line`]. The rows of it
/// that are outside the view come with the screen.
pub(crate) fn line_in(snapshot: &Snapshot, line: usize) -> Option<LogicalLine> {
    let columns = usize::from(snapshot.size.columns).max(1);
    let text = |rows: &mut dyn Iterator<Item = &[Cell]>| {
        let mut text = String::new();
        for cell in rows.flatten().filter(|cell| cell.character != '\0') {
            text.push(cell.character);
            text.push_str(cell.extra.as_deref().unwrap_or_default());
        }
        text
    };
    let wraps = |row: &&[Cell]| {
        row.last()
            .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE))
    };
    line_with(
        snapshot,
        line,
        |_| (!snapshot.above_cut).then(|| text(&mut snapshot.above.chunks(columns))),
        |_, _| {
            let rows = || snapshot.below.chunks(columns);
            // The rest of the line, and not the row after it.
            let count = rows().take_while(wraps).count() + 1;
            Some(text(&mut rows().take(count)).trim_end().to_owned())
        },
    )
}

/// `above` gets the top line of the view, and `below` the first line under it
/// and the number of all lines.
fn line_with(
    snapshot: &Snapshot,
    line: usize,
    above: impl Fn(usize) -> Option<String>,
    below_view: impl Fn(usize, usize) -> Option<String>,
) -> Option<LogicalLine> {
    let top = snapshot.history.checked_sub(snapshot.scroll_offset)?;
    let row = u16::try_from(line.checked_sub(top)?).ok()?;
    if row >= snapshot.size.rows || snapshot.size.columns == 0 {
        return None;
    }
    let mut first = row;
    while first > 0 && snapshot.row_wrapped(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < snapshot.size.rows && snapshot.row_wrapped(last) {
        last += 1;
    }
    let mut logical = LogicalLine {
        start_line: top + usize::from(first),
        end_line: top + usize::from(last),
        text: String::new(),
        cells: Vec::new(),
    };
    if first == 0 && top > 0 {
        push_unseen(&mut logical, &above(top)?, top - 1);
    }
    for row in first..=last {
        push_row(&mut logical, snapshot, row, top + usize::from(row));
    }
    let below = top + usize::from(snapshot.size.rows);
    let total = snapshot.history + usize::from(snapshot.size.rows);
    if snapshot.row_wrapped(last) && below < total {
        push_unseen(&mut logical, &below_view(below, total)?, below);
    }
    Some(logical)
}

/// The most rows of one wrapped line that are read outside the view.
const UNSEEN_ROWS: usize = 512;

impl DaemonSessionTransport {
    /// The start of the wrapped line that reaches the top row of the view
    /// from above. `None` when it cannot be read whole: half of an address
    /// must not be opened.
    fn text_above(&self, snapshot: &Snapshot, top: usize) -> Option<String> {
        let end = snapshot.size.columns - 1;
        let at = |line, column| Position { line, column };
        let from = top.saturating_sub(UNSEEN_ROWS);
        let through = self
            .client
            .text_between(self.id, at(from, 0), at(top, end))
            .ok()?;
        let row = self
            .client
            .text_between(self.id, at(top, 0), at(top, end))
            .ok()?;
        // A line break ends each row that did not wrap, so what follows the
        // last one belongs to the line of the top row.
        let line = match through.rsplit_once('\n') {
            Some((_, line)) => line,
            None if from == 0 => &through,
            None => return None,
        };
        line.strip_suffix(&row).map(str::to_owned)
    }

    /// The rest of the wrapped line that leaves the view at the bottom.
    fn text_below(&self, snapshot: &Snapshot, below: usize, total: usize) -> Option<String> {
        let through = total.min(below + UNSEEN_ROWS) - 1;
        let text = self
            .client
            .text_between(
                self.id,
                Position {
                    line: below,
                    column: 0,
                },
                Position {
                    line: through,
                    column: snapshot.size.columns - 1,
                },
            )
            .ok()?;
        match text.split_once('\n') {
            Some((line, _)) => Some(line.to_owned()),
            None if through + 1 == total => Some(text),
            None => None,
        }
    }
}

/// Adds text that is not in view. Its cells name `line`, which is outside the
/// view, so no click lands on them.
fn push_unseen(logical: &mut LogicalLine, text: &str, line: usize) {
    let position = Position { line, column: 0 };
    for character in text.chars() {
        logical.text.push(character);
        logical.cells.push((position, position));
    }
}

/// Adds one row of the view, as `Screen::line_span` reads it.
fn push_row(logical: &mut LogicalLine, snapshot: &Snapshot, row: u16, line: usize) {
    let cells = snapshot.row(row);
    let wrapped = snapshot.row_wrapped(row);
    let occupied = if wrapped {
        // A wide character that did not fit leaves the last column empty.
        let spacer = row + 1 < snapshot.size.rows
            && snapshot.row(row + 1)[0].flags.contains(CellFlags::WIDE)
            && cells.last().is_some_and(|cell| cell.character == ' ');
        cells.len() - usize::from(spacer)
    } else {
        cells
            .iter()
            .rposition(|cell| !is_blank(cell))
            .map_or(0, |index| index + 1)
    };
    for (column, cell) in cells[..occupied].iter().enumerate() {
        if cell.character == '\0' {
            continue;
        }
        let wide = cell.flags.contains(CellFlags::WIDE) && column + 1 < cells.len();
        let at = |column: usize| Position {
            line,
            column: column as u16,
        };
        let span = (at(column), at(column + usize::from(wide)));
        let extra = cell.extra.as_deref().unwrap_or_default();
        for character in std::iter::once(cell.character).chain(extra.chars()) {
            logical.text.push(character);
            logical.cells.push(span);
        }
    }
}

fn is_blank(cell: &Cell) -> bool {
    let marked = [
        CellFlags::INVERSE,
        CellFlags::UNDERLINE,
        CellFlags::STRIKETHROUGH,
    ];
    cell.character == ' '
        && cell.extra.is_none()
        && cell.foreground == Color::Default
        && cell.background == Color::Default
        && !marked.iter().any(|&flag| cell.flags.contains(flag))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// The connections that are idle when a `rustermd` goes are as gone as the
    /// one that a greeting finds so. One greeting notices it, not one for each.
    #[test]
    fn a_greeting_that_finds_the_end_drops_all_idle_connections() {
        use std::io::{BufRead, Write};

        let path = PathBuf::from(format!("/tmp/rt-gone-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        let accepted = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
        let all = Arc::clone(&accepted);
        // Answers each greeting.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                all.lock().unwrap().push(stream.try_clone().expect("clone"));
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().expect("clone");
                    let mut line = String::new();
                    let mut requests = BufReader::new(stream);
                    while requests.read_line(&mut line).is_ok_and(|count| count > 0) {
                        let hello = DaemonResponse::Hello(HelloInfo {
                            protocol_version: DAEMON_PROTOCOL_VERSION,
                            daemon_pid: 7,
                            session_count: 0,
                            uptime_secs: 0,
                            supports_atomic_delivery: false,
                            supports_delivery_auth: false,
                            supports_loop_gate: false,
                            supports_human_command_steps: false,
                        });
                        let mut answer = serde_json::to_vec(&hello).expect("json");
                        answer.push(b'\n');
                        if writer.write_all(&answer).is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });
        let client = DaemonClient::connect(&path).expect("connect");
        client.only(7);
        for _ in 0..3 {
            let conn = RpcConn::connect(&path).expect("another");
            client.idle().push(conn);
        }
        // All of them end, as with a `rustermd` that is gone.
        while accepted.lock().unwrap().len() < 4 {
            std::thread::yield_now();
        }
        for stream in accepted.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }

        let greetings = (1..=5)
            .find(|_| client.hello(DAEMON_PROTOCOL_VERSION).is_ok())
            .expect("an answer");
        assert_eq!(greetings, 2);
        let _ = fs::remove_file(path);
    }

    /// A bound window keeps greeted connections for the requests of its tabs,
    /// and its other requests use them too instead of a new one each (#378).
    #[test]
    fn a_read_reuses_a_greeted_connection() {
        let path = PathBuf::from(format!("/tmp/rt-pool-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let server = crate::daemon::DaemonServer::start(&path).expect("daemon");
        let client = DaemonClient::connect(&path).expect("connect");
        client.only(std::process::id());
        client.hello(DAEMON_PROTOCOL_VERSION).expect("a second one");
        assert_eq!(client.idle().len(), 2);
        client.status().expect("status");
        assert_eq!(client.idle().len(), 2);
        server.shutdown();
        let _ = fs::remove_file(path);
    }

    #[test]
    fn client_handles_unexpected_responses_reconnect_and_transport_fallbacks() {
        let sock = PathBuf::from(format!("/tmp/hg-dc-mock-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_bg = Arc::clone(&mode);
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_bg = Arc::clone(&conn_count);

        let srv = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let cnum = conn_count_bg.fetch_add(1, Ordering::Relaxed);
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            let req: DaemonRequest = match serde_json::from_str(line.trim()) {
                                Ok(r) => r,
                                Err(_) => break,
                            };
                            let m = mode_bg.load(Ordering::Relaxed);
                            if (m == 1 && cnum == 1) || m == 4 {
                                // Simulate broken pipe / dropped daemon connection.
                                break;
                            }
                            let resp = match req {
                                DaemonRequest::Hello { .. } if m == 0 => {
                                    DaemonResponse::Hello(HelloInfo {
                                        protocol_version: DAEMON_PROTOCOL_VERSION,
                                        daemon_pid: 42,
                                        uptime_secs: 1,
                                        session_count: 0,
                                        supports_atomic_delivery: false,
                                        supports_delivery_auth: false,
                                        supports_loop_gate: false,
                                        supports_human_command_steps: false,
                                    })
                                }
                                // Mode 2: return wrong variant (`Ok` for typed ops, `Hello` for ok ops).
                                _ if m == 2 => match req {
                                    DaemonRequest::Scroll { .. } => DaemonResponse::Error {
                                        message: "err".into(),
                                    },
                                    DaemonRequest::ScrollToBottom { .. } => {
                                        DaemonResponse::ShutdownAck
                                    }
                                    DaemonRequest::Shutdown => {
                                        DaemonResponse::Resize { changed: false }
                                    }
                                    _ => DaemonResponse::Ok,
                                },
                                // Mode 3: return Error variant for typed ops.
                                _ if m == 3 => DaemonResponse::Error {
                                    message: "forced-error".into(),
                                },
                                _ => DaemonResponse::Ok,
                            };
                            let mut out = serde_json::to_vec(&resp).unwrap();
                            out.push(b'\n');
                            if stream.write_all(&out).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // Connect & connect_or_spawn fast path against already-running mock socket.
        let client = Arc::new(DaemonClient::connect_or_spawn(&sock).unwrap());

        // Mode 2: unexpected response variants across typed methods.
        mode.store(2, Ordering::Relaxed);
        assert!(client.hello(1).is_err());
        assert!(client.status().is_err());
        let dummy_opts = crate::terminal::SpawnOptions::new("/bin/sh", "/");
        assert!(client
            .spawn_session(SpawnSessionRequest::from_options(
                "w".into(),
                dummy_opts.clone(),
                false
            ))
            .is_err());
        assert!(client.resize(0, 80, 24, 8, 16).is_err());
        assert!(client.snapshot(0).is_err());
        assert!(client.tail_lines(0, 5).is_err());
        assert!(client
            .text_between(
                0,
                Position { line: 0, column: 0 },
                Position { line: 0, column: 1 }
            )
            .is_err());
        assert!(client.program_status(0).is_err());
        assert!(client.telemetry_snapshot().is_err());
        assert!(client.scroll(0, 1).is_err());
        assert!(client.scroll_to_bottom(0).is_err());
        assert!(client.shutdown().is_err());

        // Mode 3: DaemonResponse::Error across typed methods + DaemonSessionTransport fallbacks.
        mode.store(3, Ordering::Relaxed);
        assert!(client.status().is_err());
        assert!(client
            .spawn_session(SpawnSessionRequest::from_options(
                "w".into(),
                dummy_opts,
                false
            ))
            .is_err());
        assert!(client.telemetry_snapshot().is_err());
        assert!(client.shutdown().is_err());

        let transport = DaemonSessionTransport::new(Arc::clone(&client), 99);
        assert_eq!(transport.snapshot().size.columns, 80);
        assert!(transport.tail_lines(10).is_empty());
        assert!(transport
            .text_between(
                Position { line: 0, column: 0 },
                Position { line: 0, column: 1 }
            )
            .is_empty());
        assert_eq!(transport.program_status(), (None, None));
        assert_eq!(transport.pid(), None);
        assert_eq!(transport.user_input_seq(), 0);
        drop(transport);
        drop(client);

        // Mode 1: reconnect after EOF on a non-shutdown RPC.
        let reconnect_client = {
            mode.store(0, Ordering::Relaxed);
            let c = DaemonClient::connect_or_spawn(&sock).unwrap();
            mode.store(1, Ordering::Relaxed);
            c
        };
        assert!(reconnect_client.scroll(0, 1).is_ok());

        // Drop the peer connection and unlink the socket so `shutdown()` (no retry)
        // and `status()` (reconnect fails) hit their clean error paths immediately.
        mode.store(4, Ordering::Relaxed);
        let _ = std::fs::remove_file(&sock);
        assert!(reconnect_client.shutdown().is_err());
        assert!(reconnect_client.status().is_err());
        drop(reconnect_client);

        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A daemon that answers the handshake, takes one request and closes.
    fn lossy(tag: &str) -> (PathBuf, Arc<AtomicUsize>) {
        let socket = PathBuf::from(format!("/tmp/hg-replay-{}-{tag}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let count = Arc::clone(&count);
                std::thread::spawn(move || {
                    let reader = BufReader::new(stream.try_clone().unwrap());
                    for line in reader.lines().map_while(Result::ok) {
                        if line.contains("\"hello\"") {
                            let hello = serde_json::json!({"kind":"hello",
                                "protocol_version":DAEMON_PROTOCOL_VERSION,"daemon_pid":1,
                                "uptime_secs":1,"session_count":0});
                            writeln!(stream, "{hello}").unwrap();
                        } else {
                            // The look before a stop only reads.
                            if !line.contains("\"status\"") {
                                count.fetch_add(1, Ordering::SeqCst);
                            }
                            return;
                        }
                    }
                });
            }
        });
        (socket, requests)
    }

    #[test]
    fn a_silent_daemon_costs_one_timeout_for_each_connect() {
        let path = PathBuf::from(format!("/tmp/hg-mute-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().flatten().collect();
            drop(held);
        });
        let start = std::time::Instant::now();
        assert!(DaemonClient::connect(&path).is_err());
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(15), "{took:?}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_missing_request_is_written_to_the_log_once() {
        let (socket, _) = lossy("note");
        let client = DaemonClient::connect(&socket).unwrap();
        assert!(client.note_unsupported());
        assert!(!client.note_unsupported());
        let failure = std::io::Error::other("gone");
        assert!(client.note_search_failure(&failure));
        assert!(!client.note_search_failure(&failure));
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn a_lost_answer_does_not_repeat_a_shutdown_or_a_pipeline_action() {
        let (socket, requests) = lossy("shutdown");
        let client = DaemonClient::connect(&socket).unwrap();
        assert!(client.shutdown().is_err());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        std::fs::remove_file(socket).unwrap();

        let (socket, requests) = lossy("pipeline");
        let client = DaemonClient::connect(&socket).unwrap();
        let request = crate::hive::Request::Cancel { id: "one".into() };
        assert!(client.pipeline_for(request, None, None).is_err());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        std::fs::remove_file(socket).unwrap();
    }
}

#[cfg(test)]
mod stop_record_tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    fn socket(tag: &str) -> PathBuf {
        let path = PathBuf::from(format!("/tmp/hg-rec-{}-{tag}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(record_path(&path));
        path
    }

    fn living() -> (std::process::Child, Process) {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let process = MacProcesses.one(child.id()).unwrap();
        (child, process)
    }

    fn record(rustermd: &Process, programs: &[Process]) -> Record {
        Record {
            rustermd: Some(rustermd.clone()),
            programs: programs.to_vec(),
        }
    }

    /// The process `of` as it would be if it had ended and its id were reused.
    fn ended(of: &Process) -> Process {
        let mut process = of.clone();
        process.started_us += 1;
        process
    }

    fn age(socket: &Path, by: Duration) {
        fs::File::options()
            .write(true)
            .open(record_path(socket))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - by)
            .unwrap();
    }

    #[test]
    fn no_rustermd_is_started_while_a_recorded_process_lives() {
        let socket = socket("lives");
        let (mut child, process) = living();
        write_record(&socket, &record(&process, &[])).unwrap();
        let refused = DaemonClient::connect_or_spawn(&socket)
            .map(drop)
            .unwrap_err();
        assert_eq!(refused.to_string(), STILL_STOPPING);
        assert!(!socket.exists());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!still_ending(&socket));
        assert!(!record_path(&socket).exists(), "the record is left");
    }

    #[test]
    fn a_reused_process_id_and_a_link_are_no_record() {
        let socket = socket("reused");
        let (mut child, process) = living();
        write_record(&socket, &record(&ended(&process), &[ended(&process)])).unwrap();
        assert!(!still_ending(&socket));
        // A record that is a link was not written by `write_record`.
        let real = socket.with_extension("real");
        write_record(&real, &record(&process, &[])).unwrap();
        std::os::unix::fs::symlink(record_path(&real), record_path(&socket)).unwrap();
        assert!(!still_ending(&socket));
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = fs::remove_file(record_path(&socket));
        let _ = fs::remove_file(record_path(&real));
    }

    #[test]
    fn a_program_is_waited_for_until_the_limit_unless_a_new_rustermd_listens() {
        let socket = socket("new");
        let (mut child, process) = living();
        let write = || {
            write_record(
                &socket,
                &record(&ended(&process), std::slice::from_ref(&process)),
            )
        };
        write().unwrap();
        assert!(still_ending(&socket));
        age(&socket, STOP_TIMEOUT);
        assert!(!still_ending(&socket), "one program shuts the user out");
        assert!(!record_path(&socket).exists());
        write().unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(!still_ending(&socket));
        drop(listener);
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(record_path(&socket));
    }

    #[test]
    fn only_the_program_makes_a_claude_not_an_argument() {
        use std::os::unix::process::CommandExt;
        let run = |name: &str, argument: &str| {
            let mut child = Command::new("/bin/sleep")
                .arg0(name)
                .arg(argument)
                .spawn()
                .unwrap();
            let process = MacProcesses.one(child.id()).unwrap();
            let found = is_claude(&process, None);
            child.kill().unwrap();
            child.wait().unwrap();
            found
        };
        assert!(run("claude", "30"));
        assert!(run("/opt/claude/versions/1", "30"));
        // As in `vim claude`: the name of a file.
        assert!(!run("vim", "30"));
        let mut child = Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30; :", "claude"])
            .spawn()
            .unwrap();
        let process = MacProcesses.one(child.id()).unwrap();
        assert!(!is_claude(&process, None));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Sets the time of `path` to one ahead of the clock, as after the clock
    /// was set back.
    fn ahead(path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
    }

    #[test]
    fn a_record_from_ahead_of_the_clock_is_an_old_one() {
        let socket = socket("ahead");
        let (mut child, process) = living();
        // A rustermd that serves.
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let hello = serde_json::json!({"kind":"hello","protocol_version":1,
                "daemon_pid":1,"uptime_secs":1,"session_count":0});
            writeln!(stream, "{hello}").unwrap();
        });
        write_record(&socket, &record(&process, &[])).unwrap();
        ahead(&record_path(&socket));
        assert!(!still_ending(&socket), "a serving rustermd is shut out");
        server.join().unwrap();
        let _ = fs::remove_file(&socket);
        // A program that outlived its rustermd.
        write_record(
            &socket,
            &record(&ended(&process), std::slice::from_ref(&process)),
        )
        .unwrap();
        ahead(&record_path(&socket));
        assert!(!still_ending(&socket), "it is waited for without an end");
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = fs::remove_file(record_path(&socket));
    }

    #[test]
    fn a_claim_from_ahead_of_the_clock_is_an_old_one() {
        let socket = socket("claim");
        let claim = beside(&socket, ".reopen");
        let _ = fs::remove_file(&claim);
        assert!(claim_reopen(&socket));
        assert!(!claim_reopen(&socket));
        ahead(&claim);
        assert!(claim_reopen(&socket), "no window can ever reopen");
        let _ = fs::remove_file(&claim);
    }

    /// How long a fake daemon waits for a connection, a line or a result.
    const FAKE_WAIT: Duration = Duration::from_secs(20);

    /// The next connection, with a time limit on it and on its reads.
    fn accept(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + FAKE_WAIT;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(FAKE_WAIT)).unwrap();
                    return stream;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "nobody connected");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accept: {err}"),
            }
        }
    }

    /// A daemon that answers `status` for the process `pid`, and `stop` to
    /// the request to stop. It says whether the record was there by then.
    fn stopping(socket: &Path, pid: u32, stop: Option<&'static str>) -> mpsc::Receiver<bool> {
        let listener = UnixListener::bind(socket).unwrap();
        let record = record_path(socket);
        let (said, hears) = mpsc::channel();
        // The client asks for the status on a second connection, while the
        // first one is open: each is served by itself.
        thread::spawn(move || loop {
            let mut stream = accept(&listener);
            let (record, said) = (record.clone(), said.clone());
            thread::spawn(move || {
                let reader = BufReader::new(stream.try_clone().unwrap());
                for line in reader.lines().map_while(Result::ok) {
                    if line.contains("\"shutdown\"") {
                        let there = record.exists();
                        if let Some(answer) = stop {
                            writeln!(stream, "{answer}").unwrap();
                        }
                        let _ = said.send(there);
                        return;
                    }
                    let status = serde_json::json!({"kind":"status","protocol_version":1,
                        "daemon_pid":pid,"uptime_secs":1,"sessions":[],"layout":null});
                    writeln!(stream, "{status}").unwrap();
                }
            });
        });
        hears
    }

    #[test]
    fn the_record_is_there_before_the_stop_and_goes_when_it_is_refused() {
        for (tag, answer, kept) in [
            ("refused", Some(r#"{"kind":"error","message":"no"}"#), false),
            ("silent", None, true),
        ] {
            let socket = socket(tag);
            let (mut child, process) = living();
            let server = stopping(&socket, process.pid, answer);
            let client = DaemonClient::connect_any_version(&socket).unwrap();
            assert!(client.shutdown().is_err());
            let there = server
                .recv_timeout(FAKE_WAIT)
                .unwrap_or_else(|_| panic!("{tag}: no request to stop arrived"));
            assert!(there, "{tag}: no record at the request");
            assert_eq!(record_path(&socket).exists(), kept, "{tag}");
            child.kill().unwrap();
            child.wait().unwrap();
            let _ = fs::remove_file(&socket);
            let _ = fs::remove_file(record_path(&socket));
        }
    }

    /// A rustermd that ends while it is asked is not an answer: the client goes
    /// on and starts one. Here the "program" it starts is this test binary,
    /// which cannot serve, so the error is that nothing is there.
    #[test]
    fn a_rustermd_that_ends_while_asked_is_replaced() {
        let socket = socket("closes");
        let listener = UnixListener::bind(&socket).unwrap();
        let path = socket.clone();
        let server = thread::spawn(move || {
            let stream = accept(&listener);
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            fs::remove_file(path).unwrap();
        });
        let error = DaemonClient::connect_or_spawn(&socket)
            .map(drop)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        server.join().unwrap();
    }
}

#[cfg(test)]
#[path = "daemon_answer_tests.rs"]
mod answer_tests;
