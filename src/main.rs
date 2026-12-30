use rusterm::names::{CLI, DAEMON};
use std::cell::RefCell;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use rusterm::auto_nudge::{attach_auto_nudge, AutoNudgeConfig};
use rusterm::daemon::{default_pty_socket_path, DaemonServer};
use rusterm::daemon_client::DaemonClient;
use rusterm::move_view::{self, Begin};
use rusterm::old_install;
use rusterm::window_args::{classify, Launch, WindowArgs};
use rusterm::StartWindow;
use surface_app::Runtime;
use surface_platform::{Clipboard, HostConfig, HostError, Options};

/// The end of [`daemon_signal_pair`] that the signal handler writes to.
static DAEMON_SIGNAL_END: AtomicI32 = AtomicI32::new(-1);

/// Writes one byte, which is all that is allowed here and all that is needed.
extern "C" fn handle_daemon_signal(_sig: libc::c_int) {
    // SAFETY: `write` and `__error` may be called in a signal handler. The
    // descriptor stays open, and `errno` is put back for the call that this
    // signal interrupted.
    unsafe {
        let errno = *libc::__error();
        let end = DAEMON_SIGNAL_END.load(Ordering::SeqCst);
        // When the buffer is full, a byte is there already.
        while libc::write(end, [1u8].as_ptr().cast(), 1) == -1 && *libc::__error() == libc::EINTR {}
        *libc::__error() = errno;
    }
}

/// From now on SIGTERM and SIGINT can be read at the end that is returned. Both
/// ends close when a program starts, so no tab gets one.
fn daemon_signal_pair() -> std::io::Result<UnixStream> {
    let (read, write) = UnixStream::pair()?;
    write.set_nonblocking(true)?;
    // Never closed: a signal can come until the process is gone.
    DAEMON_SIGNAL_END.store(write.into_raw_fd(), Ordering::SeqCst);
    // SAFETY: `handle_daemon_signal` only does what a signal handler may do.
    unsafe {
        let handler = handle_daemon_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    Ok(read)
}

fn main() -> ExitCode {
    // First of all, and with the environment as Claude Code made it: the
    // status line wrapper ends with the user's own command (#209).
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "statusline-tap")
    {
        return ExitCode::from(rusterm::statusline_tap::run() as u8);
    }
    // First, before there is a thread: a tab of the old app hands them on.
    let names = std::env::vars_os().map(|(name, _)| name);
    for name in old_install::inherited(names, &rusterm::names::CURRENT, &rusterm::names::OLD) {
        std::env::remove_var(name);
    }
    for (name, value) in rusterm::rush_bridge::without_old_tab(|name| std::env::var_os(name)) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    if let Some(code) = rusterm::auth::entry() {
        return code;
    }
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    if args.get(1).map(String::as_str) == Some("daemon") {
        return run_daemon_cli(&args[2..]);
    }

    if let Some(code) = rusterm::cli::maybe_run(&args) {
        return ExitCode::from(code as u8);
    }

    // Decided before anything is read, written or opened.
    let window = match classify(&args[1..]) {
        Launch::Window(window) => window,
        Launch::Unknown(arg) => {
            eprintln!("{CLI}: unknown argument '{arg}'");
            eprintln!("Usage: {CLI} [--sample | --smoke] [--restart <token>]");
            eprintln!("Run '{CLI} --help' for the commands.");
            return ExitCode::from(2);
        }
    };

    match run_gui(&window) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{CLI}: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_socket_flag(args: &[String]) -> PathBuf {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--socket" {
            if let Some(val) = args.get(i + 1) {
                return PathBuf::from(val);
            }
        } else if let Some(val) = args[i].strip_prefix("--socket=") {
            return PathBuf::from(val);
        }
        i += 1;
    }
    default_pty_socket_path()
}

fn run_daemon_cli(args: &[String]) -> ExitCode {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let socket = parse_socket_flag(rest);

    match sub {
        "serve" => {
            let mut signals = match daemon_signal_pair() {
                Ok(signals) => signals,
                Err(err) => {
                    eprintln!("{DAEMON}: cannot listen for signals: {err}");
                    return ExitCode::FAILURE;
                }
            };
            // Before the first tab, so that no program gets the higher limit.
            if let Err(err) = rusterm::open_files::raise() {
                eprintln!("{DAEMON}: cannot raise the limit of open files: {err}");
            }
            let server = match DaemonServer::start(&socket) {
                Ok(server) => server,
                Err(err) => {
                    eprintln!("{DAEMON}: failed to start at {}: {err}", socket.display());
                    return ExitCode::FAILURE;
                }
            };
            let left = socket.clone();
            // Only the socket of this daemon is removed, never a newer one.
            let bound = std::fs::symlink_metadata(&socket).map(|m| m.ino()).ok();
            let limit = rusterm::daemon::STOP_LIMIT;
            let watched = rusterm::daemon::watch_stop(server.state(), limit, move || {
                eprintln!(
                    "{DAEMON}: the stop did not finish in {}s, ending now",
                    limit.as_secs()
                );
                if std::fs::symlink_metadata(&left).map(|m| m.ino()).ok() == bound {
                    let _ = std::fs::remove_file(&left);
                }
                std::process::exit(1);
            });
            if let Err(err) = watched {
                eprintln!("{DAEMON}: the stop has no time limit: {err}");
            }
            let _auto_nudge = attach_auto_nudge(server.state().clone(), AutoNudgeConfig::default());
            let _loop_scheduler =
                rusterm::daemon::resolve_loop_store_path(&socket).and_then(|store_path| {
                    server.state().clone().attach_loop_scheduler_with_lock(
                        &store_path,
                        std::sync::Arc::new(rusterm::loops::SystemLoopClock),
                    )
                });
            let state = server.state().clone();
            let _watcher = std::thread::Builder::new()
                .name("rustermd-signal".into())
                .spawn(move || {
                    // `read_exact` goes on after an interrupted read.
                    if signals.read_exact(&mut [0]).is_ok() {
                        state.shutdown();
                    }
                    // Kept: a later signal writes to the other end.
                    std::mem::forget(signals);
                });
            server.join();
            ExitCode::SUCCESS
        }
        "status" => match DaemonClient::connect_any_version(&socket).and_then(|c| c.status()) {
            Ok(status) => {
                println!(
                    "{DAEMON} running (pid={}, protocol={}, uptime={}s, sessions={}, socket={})",
                    status.daemon_pid,
                    status.protocol_version,
                    status.uptime_secs,
                    status.sessions.len(),
                    socket.display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                if rusterm::peer::refused(&err) {
                    eprintln!("{err}");
                } else {
                    eprintln!("{DAEMON} not running at {}: {err}", socket.display());
                }
                ExitCode::FAILURE
            }
        },
        "stop" => match DaemonClient::connect_any_version(&socket).and_then(|c| c.shutdown()) {
            Ok(()) => {
                // The daemon removes the socket after the programs of all tabs
                // have ended, which may take ten seconds.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while socket.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if socket.exists() {
                    eprintln!("{DAEMON} is still stopping ({})", socket.display());
                    return ExitCode::FAILURE;
                }
                println!("{DAEMON} stopped ({})", socket.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                if rusterm::peer::refused(&err) {
                    eprintln!("{err}");
                } else {
                    eprintln!("{DAEMON} stop failed at {}: {err}", socket.display());
                }
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("Usage: {CLI} daemon <serve|status|stop> [--socket <path>]");
            ExitCode::from(2)
        }
    }
}

fn run_gui(window: &WindowArgs) -> Result<ExitCode, HostError> {
    // Before the window starts: macOS reads the default when the window opens (#405).
    rusterm::input_sign::turn_off_for_this_app();
    let mut options = Options {
        width: 1280,
        height: 800,
        ..Default::default()
    };
    // `--sample`：顯示範例資料，不啟動任何程式。
    let sample = window.sample;
    // `--smoke`：畫兩個 frame 就關閉，用來確認視窗開得起來。
    let smoke = window.smoke;
    if smoke {
        options.close_after_frames = Some(2);
    }
    let file = kept_file(window, std::env::var_os("HOME"));
    // `--restart <token>`: this window waits for the old one before it reads a file.
    let arrival_failed =
        rusterm::prepare_restart(window.restart.as_deref(), std::env::var_os("HOME")).err();
    if let Some(reason) = &arrival_failed {
        eprintln!("{CLI}: {reason}");
    }
    // Decides before the window opens whether tabs of the old app are moved
    // first. The window that a restart opens looks too, once the old one is gone.
    let begun = if sample || smoke || arrival_failed.is_some() {
        Begin::Usual(None)
    } else {
        move_view::at_start()
    };
    if let Begin::End(code) = begun {
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }
    // The rush of the app is taken now: a later update of the app must not change
    // what the tabs of this window run. The tabs report an error themselves.
    if !sample && !smoke {
        let _ = rusterm::terminal::default_shell();
    }
    let pty_socket = default_pty_socket_path();
    let mut config = HostConfig::new(options).with_left_option_as_meta();
    for font in rusterm::fonts() {
        config = config.with_font(font);
    }
    for path in rusterm::system_fallback_font_paths() {
        config = config.with_font_file(path);
    }
    surface_platform::run_with_host_config(config, move |wake, _| {
        let wake = move || wake.wake();
        let (launch, clipboard) = (rusterm::shell_launch, Clipboard::system());
        if !sample && !smoke {
            rusterm::notify::enable_os_notifications();
        }
        let arrival = match begun {
            Begin::Window(moving) => {
                let app = move_view::app(wake, &rusterm::names::CURRENT, *moving);
                let runtime = Runtime::new(StartWindow::from(app))
                    .map_err(|error| HostError::new(error.to_string()))?;
                return Ok(Rc::new(RefCell::new(runtime)));
            }
            Begin::Usual(arrival) => arrival,
            Begin::End(_) => None,
        };
        let app = if let Some(reason) = &arrival_failed {
            rusterm::restart_failed_app(wake, reason.clone()).into()
        } else if sample {
            rusterm::app(wake, rusterm::Rusterm::default()).into()
        } else if smoke {
            rusterm::live_app_with_notifier(
                wake,
                launch,
                clipboard,
                file,
                std::sync::Arc::new(rusterm::notify::MacOsNotifier),
            )
            .into()
        } else {
            if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
                rusterm::use_context_folders(std::path::Path::new(&home));
            }
            rusterm::awake::hold_with(rusterm::awake::MacOs::default(), rusterm::awake::AFTER);
            let seen = rusterm::seen::Seen::default();
            rusterm::seen::watch(&seen);
            rusterm::seen::tell_next_window(&seen);
            rusterm::open_window(
                wake,
                launch,
                clipboard,
                file,
                std::sync::Arc::new(rusterm::notify::MacOsNotifier),
                pty_socket,
                arrival,
            )
        };
        let runtime = Runtime::new(app).map_err(|error| HostError::new(error.to_string()))?;
        Ok(Rc::new(RefCell::new(runtime)))
    })
    .map(|()| ExitCode::SUCCESS)
}

/// Where the window keeps its workspaces. `None` for `--sample` and
/// `--smoke`, which neither read nor write it.
fn kept_file(window: &WindowArgs, home: Option<OsString>) -> Option<PathBuf> {
    if window.sample || window.smoke {
        return None;
    }
    let home = home.filter(|home| !home.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support")
            .join(rusterm::instance_name())
            .join("workspaces.json"),
    )
}

#[cfg(test)]
#[path = "../tests/support/home.rs"]
mod home;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_window_has_a_file() {
        let at = |flags: &[&str], home: Option<&str>| {
            let window = WindowArgs {
                sample: flags.contains(&"--sample"),
                smoke: flags.contains(&"--smoke"),
                restart: None,
            };
            kept_file(&window, home.map(OsString::from))
        };
        assert_eq!(
            at(&[], Some("/Users/a")),
            Some(PathBuf::from(
                "/Users/a/Library/Application Support/rusterm/workspaces.json"
            ))
        );
        assert_eq!(at(&["--sample"], Some("/Users/a")), None);
        assert_eq!(at(&["--smoke"], Some("/Users/a")), None);
        assert_eq!(at(&[], None), None);
        assert_eq!(at(&[], Some("")), None);
    }

    #[test]
    fn parse_socket_flag_reads_explicit_socket() {
        let args: Vec<String> = vec!["--socket".into(), "/tmp/test-pty.sock".into()];
        assert_eq!(
            parse_socket_flag(&args),
            PathBuf::from("/tmp/test-pty.sock")
        );
        let eq_args: Vec<String> = vec!["--socket=/tmp/test-eq.sock".into()];
        assert_eq!(
            parse_socket_flag(&eq_args),
            PathBuf::from("/tmp/test-eq.sock")
        );
    }
}
