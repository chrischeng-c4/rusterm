//! Window tests for sign-in checks of Claude Code, agy and Codex (#518 PR 1).
//! Every test uses isolated homes and stand-in shell scripts in temp folders,
//! never invoking real `claude`, `agy` or `codex` binaries.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::control::send_request;
use rusterm::terminal::SpawnOptions;
use rusterm::{FeatureFlag, Launch, Program, Rusterm, Session, Status, Workspace};
use serde_json::{json, Value};
use surface::Rect;
use surface_app::Event;
use surface_platform::Clipboard;
use weave_desktop::testing::Harness;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusterm-signin-it-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(fs::canonicalize(&dir).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(
        &path,
        format!("#!/bin/sh\nif [ -n \"${{RUSTERM_PROBE_ONLY:-}}\" ]; then exit 0; fi\n{body}\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    wait_until_runnable(&path);
    path
}

/// Waits until a freshly written script can be spawned without `ETXTBSY`
/// (another parallel test's fork can briefly inherit its writable fd).
/// Sets `RUSTERM_PROBE_ONLY=1` so the script body never executes.
fn wait_until_runnable(path: &Path) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match std::process::Command::new(path)
            .env("RUSTERM_PROBE_ONLY", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let status = child.wait().expect("probe script exits");
                assert!(
                    status.success(),
                    "probe script {} exited with {status}",
                    path.display()
                );
                return;
            }
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) => {
                assert!(
                    Instant::now() < until,
                    "text file busy for too long: {}",
                    path.display()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{}: {error}", path.display()),
        }
    }
}

struct LiveWin {
    harness: Harness,
    socket: PathBuf,
}

impl LiveWin {
    fn open(label: &str, bins: Vec<PathBuf>, timeout: Duration, file: Option<PathBuf>) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket = PathBuf::from(format!(
            "/tmp/rusterm-signin-it-{label}-{}-{n}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&socket);
        let sock_for_app = socket.clone();
        let harness = Harness::open(1000., 570., move |wake| {
            rusterm::sign_in_env_of_the_next_window(bins, timeout);
            rusterm::live_app_with_control(
                move || wake.wake(),
                || {
                    let mut opts = SpawnOptions::new("/bin/sh", "/tmp")
                        .env("PATH", "/usr/bin:/bin")
                        .env("PS1", "$ ");
                    opts.alone();
                    Ok(Launch {
                        options: opts,
                        fallback: false,
                    })
                },
                Clipboard::memory(),
                file,
                sock_for_app,
            )
        });
        Self { harness, socket }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let sock = self.socket.clone();
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = send_request(&sock, &method_owned, params);
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(res) = rx.try_recv() {
                return res.expect("control rpc ok");
            }
            assert!(Instant::now() < deadline, "rpc {method} timed out");
            self.harness.take_wake(Duration::from_millis(10));
        }
    }

    fn wait_for(&mut self, label: &str, timeout: Duration, mut pred: impl FnMut(&Harness) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            self.harness.draw();
            if pred(&self.harness) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {label}; saw: {:?}",
                all_names(&self.harness)
                    .into_iter()
                    .filter(|s| s.contains('·') || s.contains("Checking") || s.contains("Not"))
                    .collect::<Vec<_>>()
            );
            self.harness.take_wake(Duration::from_millis(15));
        }
    }
}

impl Drop for LiveWin {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

fn click(w: &mut Harness, id: &str) {
    w.draw();
    assert!(w.runtime().dom().by_id(id).is_some(), "missing {id}");
    w.runtime_mut().activate(id).unwrap();
    w.draw();
    w.draw();
}

fn all_names(w: &Harness) -> Vec<String> {
    let dom = w.runtime().dom();
    let Some(root) = dom.by_id("window") else {
        return vec![];
    };
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let n = dom.get(node).unwrap();
        let name = n.name();
        if !name.is_empty() {
            out.push(name.to_owned());
        }
        if let Some(t) = n.text_value() {
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        stack.extend(dom.children(node));
    }
    out
}

fn said(w: &Harness, text: &str) -> bool {
    all_names(w).iter().any(|s| s == text)
}

fn said_containing(w: &Harness, needle: &str) -> bool {
    all_names(w).iter().any(|s| s.contains(needle))
}

fn bounds(w: &Harness, id: &str) -> Rect {
    let node = w
        .runtime()
        .dom()
        .by_id(id)
        .unwrap_or_else(|| panic!("missing {id}"));
    w.runtime().computed().unwrap().nodes[node.index()].bounds
}

fn sample_model(extra_profiles: &[&str]) -> Rusterm {
    let mut h = Rusterm::new(vec![{
        let mut t = Session::new("/tmp/project", None, Program::Claude, Status::Idle);
        t.claude_session_id = Some("saved-1".into());
        let mut w = Workspace::new("project", vec![t]);
        w.folder = Some("/tmp/project".into());
        w
    }]);
    for name in extra_profiles {
        h.add_profile(name).unwrap();
    }
    h.select_profile(0);
    h
}

fn open_sample(h: Rusterm, height: f32) -> Harness {
    let mut w = Harness::open(1000., height, move |wake| {
        rusterm::app(move || wake.wake(), h)
    });
    w.draw();
    w.draw();
    w
}

#[test]
fn slow_check_does_not_block_clicks_or_other_agents_and_leaves_tabs_alone() {
    let bins = TempDir::new("slow");
    let release = bins.path().join("release");
    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "codex",
        r#"echo "Logged in using ChatGPT" >&2"#,
    );
    write_script(
        bins.path(),
        "agy",
        &format!(
            "case \"$*\" in\n\
             'login --status') while [ ! -f '{}' ]; do /bin/sleep 0.05; done; echo 'Signed in as dev@example.invalid (Google OAuth).';;\n\
             *) exit 1;;\n\
             esac",
            release.display()
        ),
    );

    let mut win = LiveWin::open(
        "slow",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(10),
        None,
    );
    let tabs_before = win.rpc("tab.list", json!({}));

    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");

    // Claude and Codex finish while agy is still checking.
    win.wait_for(
        "claude and codex settled while agy checks",
        Duration::from_secs(15),
        |h| {
            said(h, "Claude Code · Signed in")
                && said(h, "Codex · Signed in")
                && said(h, "agy · Checking…")
        },
    );

    // Clicking another control inside the dialog works immediately while agy is busy.
    click(&mut win.harness, "profile-auto-nudge-on");
    assert!(said(&win.harness, "On for this profile"));
    click(&mut win.harness, "profile-auto-nudge-inherit");
    assert!(said(&win.harness, "Inherits App Settings (Off)"));

    // Release agy and verify it settles without touching tabs or leaking email.
    fs::write(&release, "go").unwrap();
    win.wait_for("agy signed in", Duration::from_secs(15), |h| {
        said(h, "agy · Signed in")
    });
    assert!(!said_containing(&win.harness, "dev@example.invalid"));
    assert_eq!(win.rpc("tab.list", json!({})), tabs_before);
}

#[test]
fn privacy_email_and_key_never_appear_in_ui_or_saved_file() {
    let bins = TempDir::new("privacy");
    let data = TempDir::new("privacy-data");
    let save_path = data.path().join("workspaces.json");
    let secret_email = "private-account@example.invalid";
    let secret_key = "sk-fake-secret-42424242";

    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "agy",
        &format!(r#"echo "Signed in as {secret_email} (Google OAuth).""#),
    );
    write_script(
        bins.path(),
        "codex",
        &format!(r#"echo "Logged in using API key - {secret_key}" >&2"#),
    );

    let mut win = LiveWin::open(
        "privacy",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        Some(save_path.clone()),
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("all signed in", Duration::from_secs(15), |h| {
        said(h, "Claude Code · Signed in")
            && said(h, "agy · Signed in")
            && said(h, "Codex · Signed in")
    });
    assert!(!said_containing(&win.harness, secret_email));
    assert!(!said_containing(&win.harness, secret_key));

    // Also test offline / error path with secrets.
    write_script(
        bins.path(),
        "agy",
        &format!(
            r#"echo "Error: could not verify saved credentials for {secret_email}" >&2; exit 1"#
        ),
    );
    write_script(
        bins.path(),
        "codex",
        &format!(r#"echo "Error near {secret_key}" >&2; exit 1"#),
    );
    click(&mut win.harness, "agy-check");
    click(&mut win.harness, "codex-check");
    win.wait_for("not known", Duration::from_secs(15), |h| {
        said(h, "agy · Not known") && said(h, "Codex · Not known")
    });
    assert!(!said_containing(&win.harness, secret_email));
    assert!(!said_containing(&win.harness, secret_key));

    // Trigger a save so the file must exist on disk, then verify no secret was saved.
    click(&mut win.harness, "profile-auto-nudge-on");
    win.wait_for("workspaces.json saved", Duration::from_secs(5), |_| {
        save_path.is_file()
    });
    drop(win);
    assert!(
        save_path.is_file(),
        "expected saved workspaces file at {}",
        save_path.display()
    );
    let saved = fs::read_to_string(&save_path).unwrap();
    assert!(!saved.contains(secret_email));
    assert!(!saved.contains(secret_key));
}

#[test]
fn cancelled_and_zero_exit_signin_rely_on_new_check_not_exit_code() {
    let bins = TempDir::new("signin-recheck");
    let agy_state = bins.path().join("agy-state");
    let codex_state = bins.path().join("codex-state");
    let codex_login_started = bins.path().join("codex-login-started");
    let codex_login_pid = bins.path().join("codex-login.pid");
    let codex_saw_exited = bins.path().join("codex-saw-exited");
    fs::write(&agy_state, "offline").unwrap();
    fs::write(&codex_state, "out").unwrap();

    // Sign-in exits 0, and status check changes from Not known -> Not signed in
    // (so a missing follow-up check or trusting exit 0 would fail).
    write_script(
        bins.path(),
        "claude",
        r#"case "$*" in
  'auth status --json') echo '{"loggedIn":false}'; exit 1;;
  'auth login') echo 'fake login'; exit 0;;
esac"#,
    );
    write_script(
        bins.path(),
        "agy",
        &format!(
            r#"case "$*" in
  'login --status')
    if [ "$(cat '{state}')" = "offline" ]; then
      echo "Error: could not verify saved credentials: offline" >&2; exit 1
    else
      echo "Error: not signed in; run 'agy login' to sign in" >&2; exit 1
    fi;;
  'login') echo out > '{state}'; /bin/sleep 0.1; exit 0;;
esac"#,
            state = agy_state.display()
        ),
    );
    // Codex login traps HUP/TERM briefly before exiting. Because `hang_up()`
    // sends SIGKILL after `HANGUP_GRACE` (500 ms), proving exit via a marker
    // written after the trap's sleep races on a slow machine. Instead record
    // the login PID and verify from `login status` that this exact process is
    // no longer alive (neither running nor replaced as the same codex login).
    write_script(
        bins.path(),
        "codex",
        &format!(
            r#"case "$*" in
  'login status')
    if [ "$(cat '{state}')" = "in" ]; then
      pid="$(cat '{pid_file}' 2>/dev/null || true)"
      if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        stat="$(/bin/ps -o stat= -p "$pid" 2>/dev/null | tr -d ' ')"
        args="$(/bin/ps -o args= -p "$pid" 2>/dev/null || true)"
        case "$stat" in
          Z*|"") echo yes > '{saw}' ;;
          *) case "$args" in
               *codex*login*) echo no > '{saw}' ;;
               *) echo yes > '{saw}' ;;
             esac ;;
        esac
      else
        echo yes > '{saw}'
      fi
      echo "Logged in using ChatGPT" >&2; exit 0
    else
      echo "Not logged in" >&2; exit 1
    fi;;
  'login')
    trap '/bin/sleep 0.25; exit 143' HUP TERM INT
    echo $$ > '{pid_file}'
    echo started > '{started}'
    /bin/sleep 10;;
esac"#,
            state = codex_state.display(),
            pid_file = codex_login_pid.display(),
            saw = codex_saw_exited.display(),
            started = codex_login_started.display(),
        ),
    );

    let mut win = LiveWin::open(
        "signin-recheck",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("initial states", Duration::from_secs(15), |h| {
        said(h, "Claude Code · Not signed in")
            && said(h, "agy · Not known")
            && said(h, "Codex · Not signed in")
    });

    // agy login exits 0, yet the follow-up check changes state from Not known -> Not signed in.
    click(&mut win.harness, "agy-login");
    win.wait_for(
        "agy re-checked as signed out",
        Duration::from_secs(15),
        |h| h.runtime().dom().by_id("login-cancel").is_none() && said(h, "agy · Not signed in"),
    );

    // Switch codex status to signed in, start login, CANCEL it — check must wait
    // until codex login really exits, then see Signed in.
    fs::write(&codex_state, "in").unwrap();
    click(&mut win.harness, "codex-login");
    win.wait_for("codex login terminal", Duration::from_secs(15), |h| {
        codex_login_started.is_file()
            && h.runtime().dom().by_id("login-cancel").is_some()
            && said_containing(h, "Codex sign-in · this Mac")
    });
    click(&mut win.harness, "login-cancel");
    win.wait_for(
        "codex re-checked as signed in",
        Duration::from_secs(15),
        |h| said(h, "Codex · Signed in"),
    );
    assert_eq!(
        fs::read_to_string(&codex_saw_exited)
            .unwrap_or_default()
            .trim(),
        "yes",
        "follow-up check ran before cancelled sign-in process exited"
    );
}

#[test]
fn settings_recheck_only_on_open_and_explicit_check_not_subpage_return() {
    let bins = TempDir::new("recheck-once");
    let count_file = bins.path().join("agy-count");
    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "codex",
        r#"echo "Logged in using ChatGPT" >&2"#,
    );
    write_script(
        bins.path(),
        "agy",
        &format!(
            "case \"$*\" in\n\
             'login --status') echo x >> '{}'; echo 'Signed in as dev@example.invalid (Google OAuth).';;\n\
             *) exit 1;;\n\
             esac",
            count_file.display()
        ),
    );

    let mut win = LiveWin::open(
        "recheck-once",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("initial checks", Duration::from_secs(15), |h| {
        said(h, "Claude Code · Signed in")
            && said(h, "agy · Signed in")
            && said(h, "Codex · Signed in")
    });
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Extra redraws do not trigger new checks.
    win.harness.draw();
    win.harness.draw();
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Visiting a sub-page and returning keeps fresh results.
    click(&mut win.harness, "profile-logout");
    click(&mut win.harness, "profile-close");
    win.harness.draw();
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Closing and reopening starts a fresh check.
    click(&mut win.harness, "profile-close");
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("second open check", Duration::from_secs(15), |_| {
        fs::read_to_string(&count_file)
            .map(|s| s.lines().count() == 2)
            .unwrap_or(false)
    });
}

fn proc_identity(pid: libc::pid_t) -> Option<(libc::pid_t, u64, u64)> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: zeroed `proc_bsdinfo` is valid and its exact size is passed.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let got = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        );
        (got == size && info.pbi_status != libc::SZOMB).then_some((
            pid,
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        ))
    }
}

struct KillOnDrop(Option<(libc::pid_t, u64, u64)>);

impl KillOnDrop {
    fn new(pid: libc::pid_t) -> Self {
        Self(proc_identity(pid))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(expected) = self.0.take() {
            if proc_identity(expected.0) == Some(expected) {
                // SAFETY: verified same pid + start time as our stand-in process.
                unsafe {
                    libc::kill(expected.0, libc::SIGKILL);
                }
            }
        }
    }
}

fn wait_for_exit(pid: libc::pid_t, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: signal 0 only checks process existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn late_old_check_cannot_overwrite_newer_state() {
    let bins = TempDir::new("stale");
    let flag = bins.path().join("phase2");
    let started_first = bins.path().join("started-first");
    let pid_first_file = bins.path().join("pid-first");
    let release_first = bins.path().join("release-first");
    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "codex",
        r#"echo "Logged in using ChatGPT" >&2"#,
    );
    // First call records its start and PID, waits until release_first, and returns SignedOut.
    // Second call (after phase2) returns SignedIn immediately.
    write_script(
        bins.path(),
        "agy",
        &format!(
            "if [ \"$1\" != \"login\" ]; then exit 1; fi\n\
             if [ -f '{}' ]; then echo 'Signed in as dev@example.invalid (Google OAuth).'; exit 0; fi\n\
             echo $$ > '{}'\n\
             echo started > '{}'\n\
             while [ ! -f '{}' ]; do /bin/sleep 0.05; done\n\
             echo \"Error: not signed in; run 'agy login' to sign in\" >&2; exit 1",
            flag.display(),
            pid_first_file.display(),
            started_first.display(),
            release_first.display()
        ),
    );

    let mut win = LiveWin::open(
        "stale",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(10),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for(
        "first agy stand-in really running",
        Duration::from_secs(15),
        |h| started_first.is_file() && said(h, "agy · Checking…"),
    );
    let pid_first: libc::pid_t = fs::read_to_string(&pid_first_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut guard = KillOnDrop::new(pid_first);

    // Closing settings must cancel the first check and kill its process.
    click(&mut win.harness, "profile-close");
    let exited = wait_for_exit(pid_first, Duration::from_secs(3));
    if exited {
        guard.disarm();
    }
    assert!(
        exited,
        "closing settings left first agy check pid {pid_first} running"
    );

    // Reopening after switching to phase2 starts a fresh check immediately.
    fs::write(&flag, "1").unwrap();
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for(
        "agy signed in from newer check",
        Duration::from_secs(15),
        |h| said(h, "agy · Signed in"),
    );

    // Release marker (in case anything lingered); Signed in must stay.
    fs::write(&release_first, "go").unwrap();
    for _ in 0..10 {
        win.harness.take_wake(Duration::from_millis(30));
        win.harness.draw();
    }
    assert!(said(&win.harness, "agy · Signed in"));
    assert!(!said(&win.harness, "agy · Not signed in"));
}

#[test]
fn closing_window_cancels_running_check_process() {
    let bins = TempDir::new("close-win-cancel");
    let pid_file = bins.path().join("agy.pid");
    let started_file = bins.path().join("agy.started");
    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "codex",
        r#"echo "Logged in using ChatGPT" >&2"#,
    );
    write_script(
        bins.path(),
        "agy",
        &format!(
            "if [ \"$1\" != \"login\" ]; then exit 1; fi\n\
             echo $$ > '{}'; echo started > '{}'; exec /bin/sleep 30",
            pid_file.display(),
            started_file.display()
        ),
    );

    let mut win = LiveWin::open(
        "close-win-cancel",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(30),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("agy check started", Duration::from_secs(15), |h| {
        started_file.is_file() && said(h, "agy · Checking…")
    });
    let pid: libc::pid_t = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut guard = KillOnDrop(proc_identity(pid));

    drop(win);
    let exited = wait_for_exit(pid, Duration::from_secs(3));
    if exited {
        guard.disarm();
    }
    assert!(exited, "closing window left agy check pid {pid} running");
}

#[test]
fn reopening_settings_during_signout_keeps_logout_and_never_uses_old_check() {
    let bins = TempDir::new("signout-reopen");
    let state_file = bins.path().join("claude-state");
    let logout_started = bins.path().join("logout-started");
    let release_logout = bins.path().join("release-logout");
    let status_during_logout = bins.path().join("status-during-logout");
    fs::write(&state_file, "in").unwrap();

    write_script(
        bins.path(),
        "claude",
        &format!(
            r#"case "$*" in
  'auth status --json')
    if [ -f '{logout_started}' ] && [ ! -f '{release_logout}' ]; then
      echo yes > '{during}'
    fi
    if [ "$(cat '{state}')" = "in" ]; then
      echo '{{"loggedIn":true,"authMethod":"claude.ai"}}'
    else
      echo '{{"loggedIn":false}}'; exit 1
    fi;;
  'auth logout')
    echo started > '{logout_started}'
    while [ ! -f '{release_logout}' ]; do /bin/sleep 0.05; done
    echo out > '{state}'
    exit 0;;
esac"#,
            logout_started = logout_started.display(),
            release_logout = release_logout.display(),
            during = status_during_logout.display(),
            state = state_file.display(),
        ),
    );
    write_script(
        bins.path(),
        "agy",
        r#"echo "Signed in as dev@example.invalid (Google OAuth).""#,
    );
    write_script(
        bins.path(),
        "codex",
        r#"echo "Logged in using ChatGPT" >&2"#,
    );

    let mut win = LiveWin::open(
        "signout-reopen",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("initial signed in", Duration::from_secs(15), |h| {
        said(h, "Claude Code · Signed in")
            && said(h, "agy · Signed in")
            && said(h, "Codex · Signed in")
    });

    // Start sign-out and wait until it is really running.
    click(&mut win.harness, "profile-logout");
    click(&mut win.harness, "profile-confirm");
    win.wait_for("logout running", Duration::from_secs(15), |h| {
        logout_started.is_file() && said(h, "Claude Code · Checking…")
    });

    // Close and reopen settings while sign-out is still running.
    click(&mut win.harness, "profile-close");
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for(
        "agy and codex rechecked while logout still running",
        Duration::from_secs(15),
        |h| {
            said(h, "agy · Signed in")
                && said(h, "Codex · Signed in")
                && said(h, "Claude Code · Checking…")
        },
    );
    assert!(
        !status_during_logout.is_file(),
        "a Claude status check ran while sign-out was still running"
    );

    // Release sign-out and verify Claude settles as Not signed in (logout won).
    fs::write(&release_logout, "go").unwrap();
    win.wait_for(
        "claude signed out after logout",
        Duration::from_secs(15),
        |h| said(h, "Claude Code · Not signed in"),
    );
}

#[test]
fn reopening_settings_after_cancel_waits_for_late_login_exit() {
    let bins = TempDir::new("cancel-reopen");
    let codex_state = bins.path().join("codex-state");
    let login_started = bins.path().join("login-started");
    let codex_login_pid = bins.path().join("codex-login.pid");
    let codex_saw_exited = bins.path().join("codex-saw-exited");
    fs::write(&codex_state, "out").unwrap();

    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "agy",
        r#"echo "Signed in as dev@example.invalid (Google OAuth).""#,
    );
    write_script(
        bins.path(),
        "codex",
        &format!(
            r#"case "$*" in
  'login status')
    if [ "$(cat '{state}')" = "in" ]; then
      pid="$(cat '{pid_file}' 2>/dev/null || true)"
      if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        stat="$(/bin/ps -o stat= -p "$pid" 2>/dev/null | tr -d ' ')"
        args="$(/bin/ps -o args= -p "$pid" 2>/dev/null || true)"
        case "$stat" in
          Z*|"") echo yes >> '{saw}' ;;
          *) case "$args" in
               *codex*login*) echo no >> '{saw}' ;;
               *) echo yes >> '{saw}' ;;
             esac ;;
        esac
      else
        echo yes >> '{saw}'
      fi
      echo "Logged in using ChatGPT" >&2; exit 0
    else
      echo "Not logged in" >&2; exit 1
    fi;;
  'login')
    trap '/bin/sleep 0.35; exit 143' HUP TERM INT
    echo $$ > '{pid_file}'
    echo started > '{started}'
    /bin/sleep 10;;
esac"#,
            state = codex_state.display(),
            pid_file = codex_login_pid.display(),
            saw = codex_saw_exited.display(),
            started = login_started.display(),
        ),
    );

    let mut win = LiveWin::open(
        "cancel-reopen",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        None,
    );
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("initial codex signed out", Duration::from_secs(15), |h| {
        said(h, "Codex · Not signed in")
    });

    fs::write(&codex_state, "in").unwrap();
    click(&mut win.harness, "codex-login");
    win.wait_for("codex login started", Duration::from_secs(15), |h| {
        login_started.is_file() && h.runtime().dom().by_id("login-cancel").is_some()
    });

    // Cancel sign-in, immediately close and reopen settings while login exits late.
    click(&mut win.harness, "login-cancel");
    click(&mut win.harness, "profile-close");
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");

    win.wait_for(
        "codex signed in after reopen",
        Duration::from_secs(15),
        |h| said(h, "Codex · Signed in"),
    );
    let seen = fs::read_to_string(&codex_saw_exited).unwrap_or_default();
    assert!(
        !seen.is_empty() && seen.lines().all(|l| l.trim() == "yes"),
        "a status check ran before cancelled login exited: {seen:?}"
    );
}

#[test]
fn agy_and_codex_have_no_sign_out_and_shared_state_across_profiles() {
    let bins = TempDir::new("shared");
    write_script(
        bins.path(),
        "claude",
        r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
    );
    write_script(
        bins.path(),
        "agy",
        r#"echo "Signed in as dev@example.invalid (Google OAuth).""#,
    );
    write_script(bins.path(), "codex", r#"echo "Not logged in" >&2; exit 1"#);

    let mut win = LiveWin::open(
        "shared",
        vec![bins.path().to_path_buf()],
        Duration::from_secs(12),
        None,
    );
    // Add custom profile Work.
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-add");
    win.harness
        .runtime_mut()
        .dispatch(Event::Text("Work".into()))
        .unwrap();
    win.harness.draw();
    click(&mut win.harness, "profile-confirm");
    win.wait_for("work checks", Duration::from_secs(15), |h| {
        said(h, "agy · Signed in") && said(h, "Codex · Not signed in")
    });

    // Custom profile says agy and Codex are shared by all profiles.
    assert!(said(
        &win.harness,
        "The account of this Mac, shared by all profiles"
    ));
    assert!(said(&win.harness, "Signs in for all profiles"));
    // No Sign out for agy or Codex.
    assert!(win.harness.runtime().dom().by_id("agy-logout").is_none());
    assert!(win.harness.runtime().dom().by_id("codex-logout").is_none());
    // Removed hints are gone.
    assert!(!said_containing(&win.harness, "For enterprise sign-in"));
    assert!(!said_containing(
        &win.harness,
        "Both methods share Claude history"
    ));

    // agy Sign in is disabled while signed in (activating it is refused and opens no terminal).
    assert!(win.harness.runtime().dom().by_id("agy-login").is_some());
    assert!(win.harness.runtime_mut().activate("agy-login").is_err());
    win.harness.draw();
    assert!(win.harness.runtime().dom().by_id("login-cancel").is_none());

    // Switch agy to offline (NotKnown) and codex to missing CLI.
    fs::remove_file(bins.path().join("codex")).unwrap();
    write_script(
        bins.path(),
        "agy",
        r#"echo "Error: could not verify saved credentials: offline" >&2; exit 1"#,
    );
    click(&mut win.harness, "agy-check");
    click(&mut win.harness, "codex-check");
    win.wait_for(
        "agy not known and codex missing",
        Duration::from_secs(15),
        |h| said(h, "agy · Not known") && said(h, "Codex · Program not found"),
    );
    assert!(said(&win.harness, "No clear answer. Check the network."));
    assert!(said(&win.harness, "Install codex or add it to PATH."));

    // When Codex is missing, Sign in is disabled.
    assert!(win.harness.runtime().dom().by_id("codex-login").is_some());
    assert!(win.harness.runtime_mut().activate("codex-login").is_err());
    win.harness.draw();
    assert!(win.harness.runtime().dom().by_id("login-cancel").is_none());

    // When agy is Not known, Sign in still works (opens login terminal).
    write_script(
        bins.path(),
        "agy",
        r#"case "$*" in
  'login --status') echo "Error: could not verify saved credentials: offline" >&2; exit 1;;
  'login') /bin/sleep 5; exit 1;;
esac"#,
    );
    click(&mut win.harness, "agy-login");
    win.wait_for(
        "agy login terminal from not known",
        Duration::from_secs(15),
        |h| {
            h.runtime().dom().by_id("login-cancel").is_some()
                && said_containing(h, "agy sign-in · this Mac")
                && said(h, "For all profiles")
        },
    );
    click(&mut win.harness, "login-cancel");
    win.wait_for("back to settings", Duration::from_secs(15), |h| {
        h.runtime().dom().by_id("login-cancel").is_none() && said(h, "agy · Not known")
    });

    // Switch to Default: Default shares the same agy and Codex state.
    click(&mut win.harness, "profile-close");
    click(&mut win.harness, "profile-0");
    click(&mut win.harness, "profile-menu-button");
    click(&mut win.harness, "profile-manage");
    win.wait_for("default sees shared states", Duration::from_secs(15), |h| {
        said(h, "agy · Not known") && said(h, "Codex · Program not found")
    });
}

#[test]
fn default_copy_workspaces_depends_on_profile_count_and_heights_fit() {
    // Default with 1 profile: no Copy workspaces…
    let mut only = open_sample(sample_model(&[]), 570.);
    click(&mut only, "profile-menu-button");
    click(&mut only, "profile-manage");
    assert!(only.runtime().dom().by_id("profile-copy").is_none());
    assert!(said(&only, "The accounts of this Mac"));
    assert!(said(&only, "Claude Code · Not known"));
    assert!(said(&only, "agy · Not known"));
    assert!(said(&only, "Codex · Not known"));

    // Default with 2 profiles: Copy workspaces… on the name row.
    let mut two = open_sample(sample_model(&["Work"]), 570.);
    click(&mut two, "profile-menu-button");
    click(&mut two, "profile-manage");
    assert!(two.runtime().dom().by_id("profile-copy").is_some());
    assert!(said(
        &two,
        "The accounts of this Mac. All profiles share agy and Codex."
    ));
    let copy_rect = bounds(&two, "profile-copy");
    let add_rect = bounds(&two, "profile-new");
    assert!(
        (copy_rect.y - add_rect.y).abs() < 1.0,
        "Copy workspaces should be on the name row: {copy_rect:?} vs {add_rect:?}"
    );

    // Check dialog sizes at 420, 570, and 720 px for both Default and custom profile.
    for custom in [false, true] {
        for win_h in [420., 570., 720.] {
            let mut h = sample_model(&["Work"]);
            if custom {
                h.select_profile(1);
                h.profile.features.auto_nudge = FeatureFlag::Inherit;
            }
            let mut w = open_sample(h, win_h);
            click(&mut w, "profile-menu-button");
            click(&mut w, "profile-manage");
            let dlg = bounds(&w, "profile-dialog");
            let close = bounds(&w, "profile-close");
            let expected_max = if win_h == 720. { 570. } else { win_h - 28. };
            assert!(
                dlg.height <= expected_max + 0.5,
                "custom={custom} win_h={win_h}: dlg={dlg:?}"
            );
            assert!(
                close.x >= dlg.x - 0.5
                    && close.x + close.width <= dlg.x + dlg.width + 0.5
                    && close.y >= dlg.y - 0.5
                    && close.y + close.height <= dlg.y + dlg.height + 0.5,
                "custom={custom} win_h={win_h}: close={close:?} outside dlg={dlg:?}"
            );
            if win_h >= 570. {
                let content = bounds(&w, "profile-content");
                let nudge = bounds(&w, "profile-auto-nudge-segments");
                assert!(
                    nudge.y >= content.y - 0.5
                        && nudge.y + nudge.height <= content.y + content.height + 0.5,
                    "custom={custom} win_h={win_h}: Auto-Ask Nudge must be visible without scrolling: {nudge:?} vs {content:?}"
                );
            }
        }
    }
}
