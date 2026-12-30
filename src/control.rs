//! Local Unix-domain-socket control plane for Rusterm.
//!
//! Wire protocol: newline-delimited JSON over a `0600` Unix domain socket
//! (default `/tmp/rusterm-ctl-<euid>.sock`, overridable via `RUSTERM_SOCKET` on
//! the client side).
//!
//! - Request:  `{"id":1,"method":"workspace.list","params":{}}\n`
//! - Response: `{"id":1,"ok":true,"result":{...}}\n`
//!   or `{"id":1,"ok":false,"error":"...","outcome":"not_done"}\n`

use crate::awake::InWork;
use crate::caller::{self, Outcome, Patience};
use crate::names::APP;
use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Timeout for ordinary client reads/writes and waiting on UI dispatch.
/// A tty.run reply can take as long as the user's interaction.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the two sides of a request wait.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The window says that it took too long.
    pub window: Duration,
    /// The caller says once that it still waits.
    pub still_waiting: Duration,
    /// The caller gives up.
    pub caller: Duration,
    /// An MCP tool gives up. Some clients end a tool after 60 s themselves, and
    /// then nobody hears that it is not known.
    pub tool: Duration,
}

pub const LIMITS: Limits = Limits {
    window: REQUEST_TIMEOUT,
    still_waiting: Duration::from_secs(17),
    // The thread that writes the answer of the window can be late too: 55 ms of
    // work took up to 19 s in a program that macOS held back (#318). And the
    // shell of an agent often ends a command after 120 s.
    caller: Duration::from_secs(60),
    tool: Duration::from_secs(45),
};

type SharedLimits = Arc<Mutex<Limits>>;

thread_local! {
    static OF_THIS_THREAD: SharedLimits = Arc::new(Mutex::new(LIMITS));
}

/// For tests: the limits of the callers and the windows of this thread, also
/// for a command that has begun already.
#[doc(hidden)]
pub fn use_limits(limits: Limits) {
    OF_THIS_THREAD.with(|shared| {
        *shared.lock().unwrap_or_else(PoisonError::into_inner) = limits;
    });
}

pub(crate) fn limits() -> Limits {
    OF_THIS_THREAD.with(read_limits)
}

fn read_limits(shared: &SharedLimits) -> Limits {
    *shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How often a request looks whether its caller still waits.
const LOOK_FOR_CALLER: Duration = Duration::from_millis(250);

/// Maximum size of a single line-delimited JSON request (1 MiB).
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Maximum concurrent client handler threads accepted by the server.
const MAX_ACTIVE_CLIENTS: usize = 32;

/// The params of the requests that have reached the window. `None`, and nothing
/// is kept, until a test asks.
static HANDED_ON: Mutex<Option<Vec<Value>>> = Mutex::new(None);

/// For tests: how often a request with these params has reached the window since
/// the first call. That call starts the record, so a normal run keeps no text of
/// a message.
pub fn handed_on(params: &Value) -> usize {
    let mut kept = HANDED_ON.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = kept.get_or_insert_default();
    kept.iter().filter(|seen| *seen == params).count()
}

/// Default control socket path for the current effective user:
/// `/tmp/rusterm-ctl-<euid>.sock`.
pub fn default_socket_path() -> PathBuf {
    // SAFETY: `geteuid` is always safe and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/{}-ctl-{uid}.sock", crate::instance_name()))
}

/// Client-side socket path: `RUSTERM_SOCKET` if set and non-empty, otherwise
/// [`default_socket_path`].
pub fn client_socket_path() -> PathBuf {
    crate::transport::default_control_socket_path()
}

fn default_id() -> Value {
    Value::from(1u64)
}

fn default_params() -> Value {
    json!({})
}

/// A single RPC request parsed from the control socket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlRequest {
    #[serde(default = "default_id")]
    pub id: Value,
    pub method: String,
    #[serde(default = "default_params")]
    pub params: Value,
}

/// A single RPC response written back to the control socket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlResponse {
    pub id: Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Of an error: whether the command can have been carried out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
}

impl ControlResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
            outcome: None,
        }
    }

    pub fn err(id: Value, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
            outcome: Some(Outcome::NotDone),
        }
    }

    fn unless_known(mut self, outcome: Outcome) -> Self {
        if self.error.is_some() && !matches!(self.outcome, Some(Outcome::Unknown)) {
            self.outcome = Some(outcome);
        }
        self
    }
}

/// An incoming request paired with a one-shot channel for the UI thread's reply.
pub struct ControlEnvelope {
    pub request: ControlRequest,
    pub reply: mpsc::SyncSender<ControlResponse>,
    // Identity is local to the connection. A client cannot cancel another
    // request by reusing its JSON id.
    pub(crate) tty_client: Option<Arc<AtomicBool>>,
    pub(crate) peer_cred: Option<crate::mailbox::peer::PeerCred>,
    pub(crate) call: Call,
}

/// What the caller and the one who carries out its command know of each other.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    /// The caller went away, or was told that it took too long.
    pub(crate) gone: Arc<AtomicBool>,
    begun: Arc<AtomicBool>,
    /// The caller was told that it took too long, and did not leave by itself.
    told: Arc<AtomicBool>,
    /// What exists by now, for the error of a time-out, and whether that is
    /// nothing of the command.
    note: Arc<Mutex<(String, Outcome)>>,
    /// An error of the command does not say that nothing was done.
    in_doubt: Arc<AtomicBool>,
    /// Mail-only: transaction commit is durably confirmed (`COMMIT` or reconciliation).
    confirmed_commit: Arc<AtomicBool>,
    /// Claude Code did not work in the last look before the message was sent.
    pub(crate) idle: Arc<AtomicBool>,
    /// Dropped when nobody has the call any more.
    work: Arc<OnceLock<InWork>>,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            gone: Arc::default(),
            begun: Arc::default(),
            told: Arc::default(),
            note: Arc::new(Mutex::new((String::new(), Outcome::Unknown))),
            in_doubt: Arc::default(),
            confirmed_commit: Arc::default(),
            idle: Arc::default(),
            work: Arc::default(),
        }
    }
}

impl Call {
    /// The window stays awake until the caller and the window are done.
    pub(crate) fn keep(&self, work: InWork) {
        let _ = self.work.set(work);
    }

    /// Called before the first thing that cannot be taken back. `false`: the
    /// caller has given up, so nothing may be done.
    pub(crate) fn begin(&self) -> bool {
        self.begun.store(true, Ordering::SeqCst);
        !self.is_gone()
    }

    pub(crate) fn is_gone(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    /// Whether the caller was told of the time-out. A command that has a third
    /// step makes nothing more then. It does for a caller that left.
    pub(crate) fn timed_out(&self) -> bool {
        self.told.load(Ordering::SeqCst)
    }

    /// Says what the error of a time-out has to say from now on.
    pub(crate) fn exists(&self, what: impl Into<String>) {
        self.note(what.into(), Outcome::Unknown);
    }

    /// The same, while the command has done nothing and will do nothing for a
    /// caller that was told of the time-out.
    pub(crate) fn nothing_yet(&self, what: impl Into<String>) {
        self.note(what.into(), Outcome::NotDone);
    }

    fn note(&self, what: String, outcome: Outcome) {
        *self.note.lock().unwrap_or_else(PoisonError::into_inner) = (what, outcome);
    }

    /// The command ends with an error, and it, or a part of it, can have been
    /// carried out.
    pub(crate) fn is_in_doubt(&self) {
        self.in_doubt.store(true, Ordering::SeqCst);
    }

    /// Mail-only: records that the transaction commit has been durably
    /// confirmed so a subsequent control timeout reports `done` /
    /// `post_commit_error` instead of `Outcome::Unknown`.
    pub(crate) fn mark_committed(&self) {
        self.confirmed_commit.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn is_committed(&self) -> bool {
        self.confirmed_commit.load(Ordering::SeqCst)
    }

    fn outcome(&self) -> Outcome {
        match self.in_doubt.load(Ordering::SeqCst) {
            true => Outcome::Unknown,
            false => Outcome::NotDone,
        }
    }

    /// The error of a time-out. The flag is set first, so whoever reads it
    /// after this makes nothing that the text does not have.
    #[cfg(test)]
    fn time_out(&self, left: bool, nothing: &str) -> (String, Outcome) {
        let (msg, outcome, _) = self.time_out_with_committed(left, nothing);
        (msg, outcome)
    }

    fn time_out_with_committed(&self, left: bool, nothing: &str) -> (String, Outcome, bool) {
        let begun = self.give_up();
        if !left {
            self.told.store(true, Ordering::SeqCst);
        }
        if self.confirmed_commit.load(Ordering::SeqCst) {
            return (
                format!("timed out waiting for {APP} UI; the mailbox command was carried out"),
                Outcome::NotDone,
                true,
            );
        }
        let note = self.note.lock().unwrap_or_else(PoisonError::into_inner);
        let (msg, outcome) = match (note.0.is_empty(), begun) {
            (true, true) => (timed_out(true, nothing), Outcome::Unknown),
            (true, false) => (timed_out(false, nothing), Outcome::NotDone),
            (false, _) => (
                format!("timed out waiting for {APP} UI; {}", note.0),
                note.1,
            ),
        };
        (msg, outcome, false)
    }

    /// The caller does not wait any longer. Whether the command has begun: in
    /// doubt it says so, because each side writes its own flag first.
    fn give_up(&self) -> bool {
        self.gone.store(true, Ordering::SeqCst);
        self.begun.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn test_give_up(&self) -> bool {
        self.give_up()
    }

    #[cfg(test)]
    pub(crate) fn test_time_out(&self, left: bool, nothing: &str) -> (String, Outcome) {
        self.time_out(left, nothing)
    }
}

thread_local! {
    static NO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For tests: the next command that needs a thread gets none, as on a computer
/// that has too many. It counts for the windows of this thread.
#[doc(hidden)]
pub fn refuse_the_next_thread() {
    NO_THREAD.set(true);
}

pub(crate) fn is_thread_refused() -> bool {
    NO_THREAD.take()
}

/// Background Unix-domain-socket server that forwards RPCs to the UI loop.
pub struct ControlServer {
    path: PathBuf,
    inode: Option<(u64, u64)>,
    shutdown: Arc<AtomicBool>,
    wake_write: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// Binds a `0600` Unix socket at `path` and spawns the accept loop.
    ///
    /// Refuses symlinks, non-sockets, or sockets owned by another user. Cleans
    /// up a stale socket left behind by an exited process.
    pub fn start(
        path: PathBuf,
        dispatch: impl Fn(ControlEnvelope) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        prepare_socket_path(&path)?;

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "cannot create control socket directory {}: {err}",
                        parent.display()
                    )
                })?;
            }
        }

        let listener = UnixListener::bind(&path)
            .map_err(|err| format!("cannot bind control socket {}: {err}", path.display()))?;
        if let Err(err) = fs::set_permissions(&path, Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&path);
            return Err(format!(
                "cannot chmod 0600 control socket {}: {err}",
                path.display()
            ));
        }
        if let Err(err) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&path);
            return Err(format!(
                "cannot configure nonblocking control socket {}: {err}",
                path.display()
            ));
        }
        let (wake_read, wake_write) = make_wakeup_pipe().map_err(|err| {
            let _ = fs::remove_file(&path);
            format!("cannot create control wakeup pipe: {err}")
        })?;

        let inode = fs::symlink_metadata(&path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()));

        let shutdown = Arc::new(AtomicBool::new(false));
        let dispatch: Arc<dyn Fn(ControlEnvelope) + Send + Sync> = Arc::new(dispatch);
        let active_clients = Arc::new(AtomicUsize::new(0));

        let accept_shutdown = Arc::clone(&shutdown);
        let limits = OF_THIS_THREAD.with(Arc::clone);
        let thread = thread::Builder::new()
            .name("rusterm-ctl-accept".to_owned())
            .spawn(move || {
                accept_loop(
                    listener,
                    wake_read,
                    &dispatch,
                    &accept_shutdown,
                    &active_clients,
                    &limits,
                );
            })
            .map_err(|err| {
                let _ = fs::remove_file(&path);
                format!("cannot spawn control socket thread: {err}")
            })?;

        Ok(Self {
            path,
            inode,
            shutdown,
            wake_write: Some(wake_write),
            thread: Some(thread),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(wake_write) = self.wake_write.take() {
            let byte = [1u8; 1];
            // SAFETY: `wake_write` is an open non-blocking pipe write fd.
            unsafe {
                libc::write(wake_write.as_raw_fd(), byte.as_ptr().cast(), 1);
            }
            drop(wake_write);
        }
        if let Some(thread) = self.thread.take() {
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
        if let Some((dev, ino)) = self.inode {
            if let Ok(meta) = fs::symlink_metadata(&self.path) {
                if meta.dev() == dev && meta.ino() == ino {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }
}

fn make_wakeup_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a valid 2-element array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` returned two newly allocated open descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        // SAFETY: valid open pipe descriptors.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }
    Ok((read_fd, write_fd))
}

/// One of the connections that are served at the same time.
struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(
    listener: UnixListener,
    wake_read: OwnedFd,
    dispatch: &Arc<dyn Fn(ControlEnvelope) + Send + Sync>,
    shutdown: &Arc<AtomicBool>,
    active_clients: &Arc<AtomicUsize>,
    limits: &SharedLimits,
) {
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut pfds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pfds` points to 2 valid `pollfd` entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shutdown.load(Ordering::Acquire)
            || (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
        {
            break;
        }
        if (pfds[0].revents & libc::POLLIN) == 0 {
            continue;
        }
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    // A request is only taken from a program of this user.
                    let own = crate::peer::own_uid();
                    if crate::peer::check_peer(&stream, Path::new(""), own).is_err() {
                        continue;
                    }
                    if active_clients.load(Ordering::Acquire) >= MAX_ACTIVE_CLIENTS {
                        let _ = write_response(
                            &stream,
                            &ControlResponse::err(
                                Value::Null,
                                "too many concurrent control clients",
                            ),
                        );
                        continue;
                    }
                    let dispatch = Arc::clone(dispatch);
                    let shutdown = Arc::clone(shutdown);
                    let active = Arc::clone(active_clients);
                    let limits = Arc::clone(limits);
                    active.fetch_add(1, Ordering::AcqRel);
                    let spawned = thread::Builder::new()
                        .name("rusterm-ctl-client".to_owned())
                        .spawn(move || {
                            let slot = ActiveGuard(active);
                            handle_client(stream, &dispatch, &shutdown, &limits, slot);
                        });
                    if spawned.is_err() {
                        active_clients.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
    }
}

fn prepare_socket_path(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "cannot inspect control socket {}: {err}",
                path.display()
            ));
        }
    };

    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to bind control socket over symlink: {}",
            path.display()
        ));
    }

    // SAFETY: `geteuid` is always safe.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "refusing to bind control socket {} owned by uid {} (current uid {})",
            path.display(),
            meta.uid(),
            euid
        ));
    }

    if !meta.file_type().is_socket() {
        return Err(format!(
            "refusing to remove non-socket path {}",
            path.display()
        ));
    }

    match UnixStream::connect(path) {
        Ok(_) => Err(format!(
            "control socket {} is already active",
            path.display()
        )),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            fs::remove_file(path).map_err(|rm_err| {
                format!(
                    "cannot remove stale control socket {}: {rm_err}",
                    path.display()
                )
            })
        }
        Err(err) => Err(format!(
            "cannot probe existing control socket {}: {err}",
            path.display()
        )),
    }
}

fn handle_client(
    stream: UnixStream,
    dispatch: &Arc<dyn Fn(ControlEnvelope) + Send + Sync>,
    shutdown: &AtomicBool,
    limits: &SharedLimits,
    slot: ActiveGuard,
) {
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));

    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut line = Vec::new();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        line.clear();
        match read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES) {
            Ok(0) => break,
            Ok(_) => {}
            Err(ReadLineError::TooLong) => {
                let _ = write_response(
                    &stream,
                    &ControlResponse::err(Value::Null, "request line exceeds maximum length"),
                );
                break;
            }
            Err(ReadLineError::Io) => break,
        }

        let Ok(text) = std::str::from_utf8(&line) else {
            let _ = write_response(
                &stream,
                &ControlResponse::err(Value::Null, "request is not valid UTF-8"),
            );
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request: ControlRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                let _ = write_response(
                    &stream,
                    &ControlResponse::err(Value::Null, format!("invalid request JSON: {err}")),
                );
                continue;
            }
        };

        // Both sides can have been held back for longer than the caller waits.
        if caller_is_gone(&stream) {
            break;
        }

        if request.method == crate::ask::METHOD {
            let window = read_limits(limits).window;
            crate::ask::held::hold(
                &stream,
                &mut reader,
                request,
                &**dispatch,
                shutdown,
                window,
                slot,
            );
            return;
        }

        let id = request.id.clone();
        let (reply_tx, reply_rx) = mpsc::sync_channel::<ControlResponse>(1);
        let tty_client = (request.method == "tty.run").then(|| Arc::new(AtomicBool::new(false)));
        let call = Call::default();
        // To find the tab of a text can have started its shell.
        let nothing = match &*request.method {
            "tab.send" | "msg.send" => "nothing was typed",
            _ => "nothing was done",
        };
        let only_reads = caller::only_reads(&request.method, &request.params);
        let record = HANDED_ON
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let params = record.then(|| request.params.clone());
        let peer_cred = crate::mailbox::peer::socket_peer_cred(&stream);
        dispatch(ControlEnvelope {
            request,
            reply: reply_tx,
            tty_client: tty_client.clone(),
            peer_cred,
            call: call.clone(),
        });
        if let Some(params) = params {
            let mut kept = HANDED_ON.lock().unwrap_or_else(PoisonError::into_inner);
            kept.get_or_insert_default().push(params);
        }

        if let Some(client) = tty_client {
            // One private command owns this connection until it finishes.
            // Wait here, never on the GUI thread. No terminal data is streamed.
            loop {
                match reply_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(response) => {
                        let _ = write_response(&stream, &response);
                        return;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if shutdown.load(Ordering::Acquire) || peer_closed(&stream) {
                    client.store(true, Ordering::Release);
                    let (reply, _) = mpsc::sync_channel(1);
                    dispatch(ControlEnvelope {
                        request: ControlRequest {
                            id,
                            method: "tty.run".into(),
                            params: Value::Null,
                        },
                        reply,
                        tty_client: Some(client),
                        peer_cred: None,
                        call: Call::default(),
                    });
                    return;
                }
            }
        }

        let start = Instant::now();
        let mut left_us = false;
        let response = loop {
            let limit = read_limits(limits).window;
            let left = limit.saturating_sub(start.elapsed());
            match reply_rx.recv_timeout(left.min(LOOK_FOR_CALLER)) {
                Ok(resp) => break resp.unless_known(call.outcome()),
                Err(mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => {
                    if peer_closed(&stream) {
                        call.give_up();
                        left_us = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    #[cfg(test)]
                    if !call.is_committed() {
                        if let Some(hook) =
                            tests::BEFORE_TIMEOUT_DECISION_HOOK.with(|slot| slot.borrow().clone())
                        {
                            hook();
                        }
                    }
                    let (error, outcome, committed) =
                        call.time_out_with_committed(left_us, nothing);
                    if committed {
                        break ControlResponse::ok(
                            id,
                            serde_json::json!({
                                "ok": false,
                                "outcome": "done",
                                "code": "post_commit_error",
                                "message": error,
                            }),
                        );
                    }
                    break ControlResponse::err(id, error).unless_known(outcome);
                }
                // The window dropped it. The caller may have closed only its
                // writing side, so it can still read this.
                Err(mpsc::RecvTimeoutError::Disconnected) if left_us && !call.give_up() => {
                    break ControlResponse::err(
                        id,
                        format!("the caller closed its connection; {nothing}"),
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let (what, outcome) = match call.give_up() {
                        true => ("the command may have been carried out", Outcome::Unknown),
                        false => (nothing, Outcome::NotDone),
                    };
                    let error = format!("{APP} UI is shutting down; {what}");
                    break ControlResponse::err(id, error).unless_known(outcome);
                }
            }
        };

        let response = match only_reads {
            true => {
                let mut r = response;
                if r.error.is_some() {
                    r.outcome = Some(Outcome::NotDone);
                }
                r
            }
            false => response,
        };
        if write_response(&stream, &response).is_err() {
            break;
        }
    }
}

fn timed_out(begun: bool, nothing: &str) -> String {
    let what = match begun {
        true => "the command may still be carried out",
        false => nothing,
    };
    format!("timed out waiting for {APP} UI; {what}")
}

/// Whether nobody can read an answer any more. A caller that has closed only
/// its writing side still can.
fn caller_is_gone(stream: &UnixStream) -> bool {
    // SAFETY: the stream owns the fd, and no byte is read from the pointer. A
    // write of nothing sends nothing, and it says whether one is possible.
    let sent = unsafe {
        libc::send(
            stream.as_raw_fd(),
            std::ptr::NonNull::<u8>::dangling().as_ptr().cast(),
            0,
            libc::MSG_DONTWAIT,
        )
    };
    sent < 0 && io::Error::last_os_error().kind() == ErrorKind::BrokenPipe
}

fn peer_closed(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: the stream owns the fd and byte is writable for exactly one
    // byte. Peek without changing the socket's blocking mode or consuming data.
    let n = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            std::ptr::addr_of_mut!(byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
        || (n < 0
            && !matches!(
                io::Error::last_os_error().kind(),
                ErrorKind::WouldBlock | ErrorKind::Interrupted
            ))
}

enum ReadLineError {
    TooLong,
    Io,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, ReadLineError> {
    let mut total = 0;
    loop {
        let buf = reader.fill_buf().map_err(|_| ReadLineError::Io)?;
        if buf.is_empty() {
            return Ok(total);
        }
        let (take, found_newline) = match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (buf.len(), false),
        };
        if total + take > max_bytes {
            return Err(ReadLineError::TooLong);
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        total += take;
        if found_newline {
            return Ok(total);
        }
    }
}

fn write_response(mut stream: &UnixStream, response: &ControlResponse) -> io::Result<()> {
    let mut bytes =
        serde_json::to_vec(response).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

/// Sends a single RPC request over the Unix socket at `socket` and returns its
/// `result` payload on success or the error string on failure.
pub fn send_request(socket: &Path, method: &str, params: Value) -> Result<Value, String> {
    caller::ask(socket, method, params, &mut Patience::default())
        .map_err(|failed| failed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_sock(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!(
            "/tmp/rusterm-ctl-test-{label}-{}-{n}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        path
    }

    #[test]
    fn default_socket_path_includes_euid() {
        let p = default_socket_path();
        // SAFETY: always safe.
        let uid = unsafe { libc::geteuid() };
        assert_eq!(p, PathBuf::from(format!("/tmp/rusterm-ctl-{uid}.sock")));
    }

    #[test]
    fn server_sets_0600_round_trips_and_cleans_up_on_drop() {
        let sock = temp_sock("roundtrip");
        let server = ControlServer::start(sock.clone(), |env| {
            let resp = match env.request.method.as_str() {
                "ping" => {
                    ControlResponse::ok(env.request.id, json!({ "pong": env.request.params }))
                }
                other => ControlResponse::err(env.request.id, format!("unknown method: {other}")),
            };
            let _ = env.reply.send(resp);
        })
        .expect("server starts");

        let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let res = send_request(&sock, "ping", json!({ "hello": "world" })).unwrap();
        assert_eq!(res, json!({ "pong": { "hello": "world" } }));

        let err = send_request(&sock, "nope", json!({})).unwrap_err();
        assert!(err.contains("unknown method: nope"), "{err}");

        // Second server on the same active socket must fail.
        assert!(ControlServer::start(sock.clone(), |_| {}).is_err());

        drop(server);
        assert!(
            fs::symlink_metadata(&sock).is_err(),
            "socket file should be removed on Drop"
        );
    }

    /// Creates a real unbound-listener `S_IFSOCK` file on disk that refuses
    /// `connect` with `ECONNREFUSED` (without calling `listen`, so parallel
    /// test `fork()`s cannot accidentally keep it accepting connections).
    fn create_stale_socket(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: standard POSIX socket/bind/close sequence on a local path.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket() failed");
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
            let bytes = cpath.as_bytes_with_nul();
            assert!(bytes.len() <= addr.sun_path.len(), "socket path too long");
            for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
                *dst = src as libc::c_char;
            }
            let rc = libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            );
            libc::close(fd);
            assert_eq!(rc, 0, "bind() failed: {}", io::Error::last_os_error());
        }
    }

    #[test]
    fn server_refuses_symlink_and_regular_file_and_cleans_stale_socket() {
        // Symlink refused.
        let target = temp_sock("sym-target");
        let link = temp_sock("sym-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = ControlServer::start(link.clone(), |_| {}).err().unwrap();
        assert!(err.contains("symlink"), "{err}");
        let _ = fs::remove_file(&link);

        // Regular file refused.
        let file = temp_sock("regular");
        fs::write(&file, "keep").unwrap();
        let err = ControlServer::start(file.clone(), |_| {}).err().unwrap();
        assert!(err.contains("non-socket"), "{err}");
        let _ = fs::remove_file(&file);

        // Stale socket is cleaned up and rebound.
        let stale = temp_sock("stale");
        create_stale_socket(&stale);
        assert!(fs::symlink_metadata(&stale).is_ok());
        let server = ControlServer::start(stale.clone(), |env| {
            let _ = env
                .reply
                .send(ControlResponse::ok(env.request.id, json!(true)));
        })
        .expect("stale socket should be replaced");
        assert_eq!(send_request(&stale, "ok", json!({})).unwrap(), json!(true));
        drop(server);
    }

    /// The caller hears "nothing was done" only when that is so.
    #[test]
    fn a_command_begins_or_is_given_up() {
        let call = Call::default();
        assert!(!call.give_up());
        assert!(!call.begin(), "given up before it began");
        let call = Call::default();
        assert!(call.begin());
        assert!(call.give_up());
        let nothing = "nothing was done";
        assert!(timed_out(true, nothing).contains("may still be carried out"));
        assert!(timed_out(false, nothing).contains(nothing));
    }

    /// What the window gets of a request that lay in the socket until `then`.
    fn handed_on_after(then: impl FnOnce(UnixStream)) -> usize {
        let (mut caller, stream) = UnixStream::pair().unwrap();
        writeln!(caller, "{}", json!({"id": 1, "method": "tab.open"})).unwrap();
        then(caller);
        let count = Arc::new(AtomicUsize::new(0));
        let counts = Arc::clone(&count);
        let dispatch: Arc<dyn Fn(ControlEnvelope) + Send + Sync> = Arc::new(move |env| {
            counts.fetch_add(1, Ordering::SeqCst);
            let _ = env.reply.send(ControlResponse::ok(json!(1), json!(true)));
        });
        let limits = Arc::new(Mutex::new(LIMITS));
        let slot = ActiveGuard(Arc::new(AtomicUsize::new(1)));
        handle_client(stream, &dispatch, &AtomicBool::new(false), &limits, slot);
        count.load(Ordering::SeqCst)
    }

    /// A window that takes every question and answers none. Other methods are
    /// answered.
    fn takes_questions(sock: PathBuf) -> (ControlServer, Arc<Mutex<Vec<ControlEnvelope>>>) {
        let held = Arc::new(Mutex::new(Vec::new()));
        let keeps = Arc::clone(&held);
        let server = ControlServer::start(sock, move |env| {
            let id = env.request.id.clone();
            let asks = env.request.method == crate::ask::METHOD;
            let result = json!({ "state": "waiting" });
            let _ = env.reply.try_send(ControlResponse::ok(id, result));
            if asks {
                keeps.lock().unwrap().push(env);
            }
        })
        .expect("server starts");
        (server, held)
    }

    fn first_line(stream: &UnixStream) -> String {
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        line
    }

    fn ask(sock: &Path) -> (UnixStream, String) {
        let mut stream = UnixStream::connect(sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id": 1, "method": "ask.user", "params": {}})
        )
        .unwrap();
        let line = first_line(&stream);
        (stream, line)
    }

    #[test]
    fn a_question_that_waits_takes_no_place_of_the_other_commands() {
        let sock = temp_sock("held");
        let (server, _held) = takes_questions(sock.clone());
        let mut waiting = Vec::new();
        for _ in 0..MAX_ACTIVE_CLIENTS + 2 {
            let (stream, line) = ask(&sock);
            assert!(line.contains("waiting"), "{line}");
            waiting.push(stream);
        }
        drop(server);
    }

    #[test]
    fn a_window_that_does_not_take_a_question_is_given_up() {
        let sock = temp_sock("late-ask");
        use_limits(Limits {
            window: Duration::from_millis(300),
            ..LIMITS
        });
        let held = Arc::new(Mutex::new(Vec::new()));
        let keeps = Arc::clone(&held);
        let server = ControlServer::start(sock.clone(), move |env| {
            keeps.lock().unwrap().push(env);
        })
        .expect("server starts");
        let (_stream, line) = ask(&sock);
        use_limits(LIMITS);
        assert!(line.contains("the question is not shown"), "{line}");
        drop(server);
    }

    /// The window was held back, and its caller gave up in the meantime (#354).
    #[test]
    fn a_request_whose_caller_has_gone_does_not_reach_the_window() {
        assert_eq!(handed_on_after(drop), 0);
    }

    /// As `nc -U` does it. The caller still reads.
    #[test]
    fn a_request_of_a_half_closed_caller_reaches_the_window() {
        let mut open = None;
        let count = handed_on_after(|caller| {
            caller.shutdown(std::net::Shutdown::Write).unwrap();
            open = Some(caller);
        });
        assert_eq!(count, 1);
        let mut answer = String::new();
        BufReader::new(open.unwrap())
            .read_line(&mut answer)
            .unwrap();
        assert!(answer.contains("true"), "{answer}");
    }

    /// It closes only its writing side, so it can still read the answer.
    #[test]
    fn a_half_closed_caller_hears_that_nothing_was_done() {
        let sock = temp_sock("half");
        let server = ControlServer::start(sock.clone(), |env| {
            thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(10);
                while !env.call.gone.load(Ordering::SeqCst) && Instant::now() < end {
                    thread::sleep(Duration::from_millis(5));
                }
                // As the window does it: no answer.
                drop(env);
            });
        })
        .expect("server starts");
        let mut stream = UnixStream::connect(&sock).unwrap();
        writeln!(stream, "{}", json!({"id": 1, "method": "tab.open"})).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let answer: ControlResponse = serde_json::from_str(&line).unwrap();
        let error = answer.error.expect("an error");
        assert_eq!(error, "the caller closed its connection; nothing was done");
        drop(server);
    }

    #[test]
    fn unless_known_preserves_explicit_unknown_outcome() {
        let mut resp = ControlResponse::err(json!(1), "outcome unknown");
        resp.outcome = Some(Outcome::Unknown);
        let preserved = resp.unless_known(Outcome::NotDone);
        assert_eq!(
            preserved.outcome,
            Some(Outcome::Unknown),
            "unless_known must never downgrade an explicit Unknown outcome to NotDone"
        );

        let not_done =
            ControlResponse::err(json!(2), "rejected before begin").unless_known(Outcome::NotDone);
        assert_eq!(not_done.outcome, Some(Outcome::NotDone));
    }

    #[test]
    fn serve_connection_timeout_after_confirmed_commit_emits_done_envelope_and_retries_once() {
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck
                && armed_hook.load(Ordering::SeqCst)
                && !once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(|p| p.into_inner());
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("post-commit serve_connection barrier resume must arrive");
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture(
                "ctl-post-commit-timeout",
                Some(fault),
                Some(Arc::clone(&armed)),
            );

        let body_canary = "CTL_POST_COMMIT_CANARY_9901";
        let (mut caller, server_stream) = UnixStream::pair().expect("socket pair");
        caller
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set caller read timeout");
        writeln!(
            caller,
            "{}",
            json!({
                "id": 990,
                "method": "mail.send",
                "params": {
                    "to": crate::mailbox::rpc::tests::BEGIN_FIXED_RECIPIENT_ID,
                    "body": body_canary,
                    "key": "ctl-to-1",
                }
            })
        )
        .expect("write mail.send request");

        let hub_dispatch = Arc::clone(&hub);
        let dispatch: Arc<dyn Fn(ControlEnvelope) + Send + Sync> = Arc::new(move |mut env| {
            env.peer_cred = Some(peer_a);
            hub_dispatch.enqueue(env);
        });
        let limits = Arc::new(Mutex::new(Limits {
            window: Duration::from_millis(120),
            ..LIMITS
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_srv = Arc::clone(&shutdown);
        let server_thread = thread::spawn(move || {
            let slot = ActiveGuard(Arc::new(AtomicUsize::new(1)));
            handle_client(server_stream, &dispatch, &shutdown_srv, &limits, slot);
        });

        paused_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must commit and pause in PostCommitPermissionCheck");

        // Keep client socket open while handle_client hits its 120ms deadline.
        let mut raw_line = String::new();
        BufReader::new(&caller)
            .read_line(&mut raw_line)
            .expect("read timeout envelope from serve_connection");
        let _ = resume_tx.try_send(());
        server_thread.join().expect("serve_connection thread exits");
        sync_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must finish post-commit cycle");

        let resp: Value = serde_json::from_str(raw_line.trim()).expect("parse JSON envelope");
        assert_eq!(resp["ok"], json!(true), "outer envelope must be ok: {resp}");
        assert_eq!(resp["id"], json!(990));
        assert_eq!(resp["result"]["ok"], json!(false), "{resp}");
        assert_eq!(resp["result"]["outcome"], json!("done"), "{resp}");
        assert_eq!(resp["result"]["code"], json!("post_commit_error"), "{resp}");
        let msg = resp["result"]["message"]
            .as_str()
            .expect("post_commit_error message");
        assert!(!msg.is_empty() && !msg.contains(body_canary), "{resp}");

        // Same-key retry must deduplicate to the single committed row.
        let (retry_tx, retry_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: ControlRequest {
                id: json!(991),
                method: "mail.send".into(),
                params: json!({
                    "to": crate::mailbox::rpc::tests::BEGIN_FIXED_RECIPIENT_ID,
                    "body": body_canary,
                    "key": "ctl-to-1",
                }),
            },
            reply: retry_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let retry = retry_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("retry reply");
        sync_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker finishes retry");
        assert!(retry.ok, "retry failed: {retry:?}");
        let res = retry.result.expect("retry result");
        assert_eq!(res["deduplicated"], json!(true), "{res}");
        assert_eq!(
            crate::mailbox::rpc::tests::test_list_sent_ids(&store).len(),
            1
        );
    }

    pub(super) type BeforeTimeoutDecisionHook = Arc<dyn Fn() + Send + Sync>;

    thread_local! {
        pub(super) static BEFORE_TIMEOUT_DECISION_HOOK:
            std::cell::RefCell<Option<BeforeTimeoutDecisionHook>> =
            const { std::cell::RefCell::new(None) };
    }

    struct BeforeTimeoutDecisionGuard(Option<BeforeTimeoutDecisionHook>);

    impl BeforeTimeoutDecisionGuard {
        fn install(hook: BeforeTimeoutDecisionHook) -> Self {
            let prev = BEFORE_TIMEOUT_DECISION_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for BeforeTimeoutDecisionGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            BEFORE_TIMEOUT_DECISION_HOOK.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }

    #[test]
    fn serve_connection_commit_between_check_and_timeout_still_reports_done() {
        let (pre_commit_tx, pre_commit_rx) = mpsc::sync_channel::<()>(1);
        let (commit_go_tx, commit_go_rx) = mpsc::sync_channel::<()>(1);
        let commit_go_rx = Arc::new(Mutex::new(commit_go_rx));
        let (committed_tx, committed_rx) = mpsc::sync_channel::<()>(1);
        let committed_rx = Arc::new(Mutex::new(committed_rx));
        let (post_resume_tx, post_resume_rx) = mpsc::sync_channel::<()>(1);
        let post_resume_rx = Arc::new(Mutex::new(post_resume_rx));
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let pre_once = Arc::new(AtomicBool::new(false));
        let post_once = Arc::new(AtomicBool::new(false));
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit
                && armed_hook.load(Ordering::SeqCst)
                && !pre_once.swap(true, Ordering::SeqCst)
            {
                let _ = pre_commit_tx.try_send(());
                let rx = commit_go_rx.lock().unwrap_or_else(|p| p.into_inner());
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("late-commit go signal must arrive");
            } else if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck
                && armed_hook.load(Ordering::SeqCst)
                && !post_once.swap(true, Ordering::SeqCst)
            {
                let _ = committed_tx.try_send(());
                let rx = post_resume_rx.lock().unwrap_or_else(|p| p.into_inner());
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("late-commit post-commit resume must arrive");
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            crate::mailbox::rpc::tests::setup_begin_hub_fixture(
                "ctl-late-commit-race",
                Some(fault),
                Some(Arc::clone(&armed)),
            );

        let body_canary = "CTL_LATE_COMMIT_CANARY_9921";
        let (mut caller, server_stream) = UnixStream::pair().expect("socket pair");
        caller
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set caller read timeout");
        writeln!(
            caller,
            "{}",
            json!({
                "id": 992,
                "method": "mail.send",
                "params": {
                    "to": crate::mailbox::rpc::tests::BEGIN_FIXED_RECIPIENT_ID,
                    "body": body_canary,
                    "key": "ctl-late-1",
                }
            })
        )
        .expect("write mail.send request");

        let hub_dispatch = Arc::clone(&hub);
        let dispatch: Arc<dyn Fn(ControlEnvelope) + Send + Sync> = Arc::new(move |mut env| {
            env.peer_cred = Some(peer_a);
            hub_dispatch.enqueue(env);
        });
        let limits = Arc::new(Mutex::new(Limits {
            window: Duration::from_millis(120),
            ..LIMITS
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_srv = Arc::clone(&shutdown);
        let (saw_uncommitted_tx, saw_uncommitted_rx) = mpsc::sync_channel::<()>(1);
        let hook_once = Arc::new(AtomicBool::new(false));
        let server_thread = thread::spawn(move || {
            let hook: BeforeTimeoutDecisionHook = Arc::new(move || {
                if !hook_once.swap(true, Ordering::SeqCst) {
                    let _ = saw_uncommitted_tx.try_send(());
                    let _ = commit_go_tx.try_send(());
                    let rx = committed_rx.lock().unwrap_or_else(|p| p.into_inner());
                    rx.recv_timeout(Duration::from_secs(5))
                        .expect("worker must finish COMMIT before timeout decision proceeds");
                }
            });
            let _hook_guard = BeforeTimeoutDecisionGuard::install(hook);
            let slot = ActiveGuard(Arc::new(AtomicUsize::new(1)));
            handle_client(server_stream, &dispatch, &shutdown_srv, &limits, slot);
        });

        pre_commit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must pause before COMMIT");
        saw_uncommitted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server must pass first is_committed()==false check before commit");

        let mut raw_line = String::new();
        BufReader::new(&caller)
            .read_line(&mut raw_line)
            .expect("read timeout envelope from serve_connection");
        let _ = post_resume_tx.try_send(());
        server_thread.join().expect("serve_connection thread exits");
        sync_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must finish late-commit cycle");

        let resp: Value = serde_json::from_str(raw_line.trim()).expect("parse JSON envelope");
        assert_eq!(
            resp["ok"],
            json!(true),
            "late commit between is_committed check and time_out must still emit outer ok:true done envelope: {resp}"
        );
        assert_eq!(resp["id"], json!(992));
        assert_eq!(resp["result"]["ok"], json!(false), "{resp}");
        assert_eq!(resp["result"]["outcome"], json!("done"), "{resp}");
        assert_eq!(resp["result"]["code"], json!("post_commit_error"), "{resp}");

        // Same-key retry must confirm the single committed row.
        let (retry_tx, retry_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: ControlRequest {
                id: json!(993),
                method: "mail.send".into(),
                params: json!({
                    "to": crate::mailbox::rpc::tests::BEGIN_FIXED_RECIPIENT_ID,
                    "body": body_canary,
                    "key": "ctl-late-1",
                }),
            },
            reply: retry_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let retry = retry_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("retry reply");
        sync_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker finishes retry");
        assert!(retry.ok, "retry failed: {retry:?}");
        let res = retry.result.expect("retry result");
        assert_eq!(res["deduplicated"], json!(true), "{res}");
        assert_eq!(
            crate::mailbox::rpc::tests::test_list_sent_ids(&store).len(),
            1
        );
    }
}
