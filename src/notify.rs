//! Rate-limited background notifications and macOS Dock attention when an
//! agent session transitions into `Waiting`, `Failed`, `Done`, or exits with a
//! non-zero status while its tab is hidden or the Rusterm window is unfocused.
//!
//! Uses only `libc` and raw Objective-C runtime FFI (`objc_getClass`,
//! `sel_registerName`, `objc_msgSend`) with zero extra crates. Real OS
//! foreground detection is opt-in via [`enable_os_notifications`] so headless
//! `Harness` tests, `--sample`, and `--smoke` never touch Cocoa or spawn
//! `osascript`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::live::SessionId;
use crate::terminal::{BlockKind, ExitStatus};
use crate::{Program, Session, Status};

/// Minimum interval between notifications for the same session.
pub const MIN_NOTIFY_INTERVAL: Duration = Duration::from_secs(5);

/// A signed-in `agy` says for about a second at its start that it waits to sign
/// in (#414). Only a report that stays this long is worth a notification.
pub const AUTH_GRACE: Duration = Duration::from_secs(5);

/// Only enabled by `main.rs` for real interactive GUI launches (not `--sample`,
/// not `--smoke`, and never in unit or `Harness` tests).
static OS_NOTIFICATIONS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enables macOS foreground detection and Dock attention for real interactive
/// GUI runs.
pub fn enable_os_notifications() {
    OS_NOTIFICATIONS_ENABLED.store(true, Ordering::Release);
}

/// Returns whether OS notifications have been enabled for this process.
pub fn os_notifications_enabled() -> bool {
    OS_NOTIFICATIONS_ENABLED.load(Ordering::Acquire)
}

/// Returns whether the macOS application is currently active (in foreground).
/// Safe to call only when `OS_NOTIFICATIONS_ENABLED` is true.
pub fn app_is_active() -> bool {
    if !os_notifications_enabled() {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        macos::is_active()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// A sanitized desktop notification ready for delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

/// Delivery sink for desktop notifications (swappable in tests).
pub trait Notifier: Send + Sync {
    fn send(&self, notification: &Notification);
}

/// Silent notifier used by tests and `--sample` / `--smoke` runs.
#[derive(Default)]
pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn send(&self, _notification: &Notification) {}
}

/// Native macOS notification sender using gentle Dock bounce plus a single
/// background `osascript` worker with argv parameters so untrusted OSC 7501
/// strings are never interpolated into AppleScript source.
#[derive(Default)]
pub struct MacOsNotifier;

impl Notifier for MacOsNotifier {
    fn send(&self, notification: &Notification) {
        if os_notifications_enabled() {
            request_dock_attention();
        }
        dispatch_notification(Notification {
            title: sanitize(&notification.title),
            body: sanitize(&notification.body),
        });
    }
}

fn sanitize(input: &str) -> String {
    input
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect()
}

/// Requests gentle Dock bounce (`NSInformationalRequest = 10`) on macOS.
fn request_dock_attention() {
    #[cfg(target_os = "macos")]
    {
        macos::request_dock_attention();
    }
}

/// Sends `notification` to a single background delivery thread so the UI thread
/// never blocks and `osascript` processes are always reaped.
fn dispatch_notification(notification: Notification) {
    #[cfg(target_os = "macos")]
    {
        static SENDER: OnceLock<mpsc::SyncSender<Notification>> = OnceLock::new();
        let tx = SENDER.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Notification>(32);
            let _ = std::thread::Builder::new()
                .name("rusterm-notify".to_owned())
                .spawn(move || {
                    while let Ok(note) = rx.recv() {
                        let _ = std::process::Command::new("/usr/bin/osascript")
                            .args([
                                "-e",
                                "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run",
                                "--",
                                &note.title,
                                &note.body,
                            ])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                });
            tx
        });
        let _ = tx.try_send(notification);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = notification;
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;

    /// `NSApplication.RequestUserAttentionType.informationalRequest`.
    const NS_INFORMATIONAL_REQUEST: isize = 10;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const libc::c_char) -> *mut c_void;
        fn sel_registerName(name: *const libc::c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *mut c_void;
    }

    extern "C" {
        fn pthread_main_np() -> libc::c_int;
    }

    /// Returns `[NSApplication sharedApplication]` only when running on the
    /// main thread and an `NSApplication` instance already exists.
    unsafe fn shared_application() -> *mut c_void {
        if pthread_main_np() == 0 || NSApp.is_null() {
            return std::ptr::null_mut();
        }
        let cls = objc_getClass(c"NSApplication".as_ptr());
        if cls.is_null() {
            return std::ptr::null_mut();
        }
        let sel = sel_registerName(c"sharedApplication".as_ptr());
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send(cls, sel)
    }

    pub fn is_active() -> bool {
        // SAFETY: guarded to main thread with an already-initialized NSApp;
        // `objc_msgSend` is cast to the exact non-variadic arm64/x86_64 ABI.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return true;
            }
            let sel = sel_registerName(c"isActive".as_ptr());
            let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i8 =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            send(app, sel) != 0
        }
    }

    pub fn request_dock_attention() {
        // SAFETY: guarded to main thread with an already-initialized NSApp;
        // `objc_msgSend` is cast to the exact non-variadic arm64/x86_64 ABI.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            let sel = sel_registerName(c"requestUserAttention:".as_ptr());
            let send: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) -> isize =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let _ = send(app, sel, NS_INFORMATIONAL_REQUEST);
        }
    }
}

struct SessionState {
    last_status: Status,
    /// Whether a question of the tab waited then.
    asked: bool,
    last_exit: Option<ExitStatus>,
    last_notified_at: Option<Instant>,
    /// When a question of the tab was last notified.
    question_notified_at: Option<Instant>,
    sign_in: SignIn,
}

/// How far the sign-in report of an `agy` is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SignIn {
    None,
    /// It notifies then, if it is still there.
    Due(Instant),
    /// It was there for long enough.
    Over,
}

type Waker = Arc<dyn Fn(SessionId) + Send + Sync>;

/// Tracks per-session transitions and rate-limits background notifications.
pub struct NotificationTracker {
    window_focused: bool,
    sessions: HashMap<SessionId, SessionState>,
    /// Asks to be checked again for a tab. A tab whose report stays says
    /// nothing more by itself.
    wake: Option<Waker>,
}

impl Default for NotificationTracker {
    fn default() -> Self {
        Self {
            window_focused: true,
            sessions: HashMap::new(),
            wake: None,
        }
    }
}

impl NotificationTracker {
    /// The same, which calls `wake` when a tab has to be checked again.
    pub(crate) fn waking(wake: impl Fn(SessionId) + Send + Sync + 'static) -> Self {
        Self {
            wake: Some(Arc::new(wake)),
            ..Self::default()
        }
    }

    /// Whether a report that was held back is due, so the tab has to be checked.
    pub(crate) fn is_due(&self, id: SessionId, now: Instant) -> bool {
        let of = self.sessions.get(&id);
        of.is_some_and(|of| matches!(of.sign_in, SignIn::Due(at) if now >= at))
    }

    /// Whether a question of the tab came or went since the last check. The
    /// tab shows another status then, and no report of its program says so.
    pub(crate) fn is_news(&self, id: SessionId, asking: bool) -> bool {
        self.sessions.get(&id).is_some_and(|of| of.asked) != asking
    }

    pub fn set_window_focused(&mut self, focused: bool) {
        self.window_focused = focused;
    }

    pub fn forget(&mut self, id: SessionId) {
        self.sessions.remove(&id);
    }

    /// Evaluates a session update at `now` and returns a [`Notification`] when
    /// a hidden tab (or unfocused window) transitions into `Waiting`, `Failed`,
    /// `Done`, or a non-zero [`ExitStatus`], respecting [`MIN_NOTIFY_INTERVAL`].
    pub fn check(
        &mut self,
        id: SessionId,
        is_active_tab: bool,
        session: &Session,
        now: Instant,
    ) -> Option<Notification> {
        let entry = self.sessions.entry(id).or_insert(SessionState {
            last_status: Status::Idle,
            asked: false,
            last_exit: None,
            last_notified_at: None,
            question_notified_at: None,
            sign_in: SignIn::None,
        });
        let mut previous = entry.last_status;
        let previous_exit = entry.last_exit;
        let current = session.shown_status();
        let current_exit = session.exit;
        entry.last_status = current;
        entry.asked = session.asking;
        entry.last_exit = current_exit;

        let signs_in = session.program == Program::Agy
            && current == Status::Waiting
            && session.block_kind == Some(BlockKind::Auth)
            && current_exit.is_none();
        let mut stayed = false;
        match (signs_in, entry.sign_in) {
            (true, SignIn::None) => {
                entry.sign_in = SignIn::Due(now + AUTH_GRACE);
                if let Some(wake) = self.wake.clone() {
                    // Without a thread it notifies at the next report only.
                    let _ = std::thread::Builder::new()
                        .name("rusterm-sign-in".to_owned())
                        .spawn(move || {
                            std::thread::sleep(AUTH_GRACE);
                            wake(id);
                        });
                }
                return None;
            }
            (true, SignIn::Due(at)) if now < at => return None,
            (true, SignIn::Due(_)) => {
                entry.sign_in = SignIn::Over;
                stayed = true;
            }
            (true, SignIn::Over) => {}
            (false, state) => {
                // Another report took its place before it notified anybody.
                if matches!(state, SignIn::Due(_)) {
                    previous = Status::Idle;
                }
                entry.sign_in = SignIn::None;
            }
        }

        let failed_exit =
            current_exit.is_some_and(|e| !e.success()) && previous_exit != current_exit;
        let status_changed = matches!(current, Status::Waiting | Status::Failed | Status::Done)
            && (previous != current || stayed);

        if !status_changed && !failed_exit {
            return None;
        }
        // Do not notify when the user is already viewing this tab in the focused window.
        if is_active_tab && self.window_focused {
            return None;
        }
        // A question comes through: another notice before it would say
        // something that is not true any more. Between questions the limit
        // stays.
        let question = status_changed && current == Status::Waiting && session.asking;
        let last = match question {
            true => entry.question_notified_at,
            false => entry.last_notified_at,
        };
        if last.is_some_and(|at| now.saturating_duration_since(at) < MIN_NOTIFY_INTERVAL) {
            return None;
        }
        entry.last_notified_at = Some(now);
        if question {
            entry.question_notified_at = Some(now);
        }

        if failed_exit && !status_changed {
            let title = format!(
                "{} ({}) · Exited",
                sanitize(session.display_name()),
                session.program.label()
            );
            let body = match current_exit {
                Some(ExitStatus::Code(code)) => format!("Session exited with code {code}"),
                Some(ExitStatus::Signal(signal)) => format!("Session exited by signal {signal}"),
                None => "Session exited with an error".to_owned(),
            };
            return Some(Notification { title, body });
        }

        let reason = match (current, session.block_kind) {
            (Status::Waiting, _) if session.asking => "needs an answer",
            (Status::Waiting, Some(kind)) => kind.label(),
            (Status::Waiting, None) => "Waiting",
            (Status::Failed, _) => "Failed",
            (Status::Done, _) => "Done",
            _ => unreachable!(),
        };
        let title = format!(
            "{} ({}) · {reason}",
            sanitize(session.display_name()),
            session.program.label()
        );
        // The text of a question stays in the window: a notification is kept.
        let asked = (current == Status::Waiting && session.asking)
            .then(|| "A question is waiting in the window".to_owned());
        let body = asked
            .or_else(|| {
                session
                    .task_summary
                    .as_deref()
                    .map(sanitize)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| match current {
                Status::Waiting => "Waiting for reply".to_owned(),
                Status::Failed => "Agent reported error".to_owned(),
                Status::Done => "Session finished".to_owned(),
                _ => String::new(),
            });
        Some(Notification { title, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(status: Status, kind: Option<BlockKind>, summary: Option<&str>) -> Session {
        let mut s = Session::new("~/dev/auth-service", Some("main"), Program::Agy, status);
        s.block_kind = kind;
        s.task_summary = summary.map(str::to_owned);
        s
    }

    #[test]
    fn notifies_once_on_background_transition_to_waiting_or_done() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();

        // Active tab in focused window does not notify.
        let waiting = session(
            Status::Waiting,
            Some(BlockKind::Permission),
            Some("Allow cargo test?"),
        );
        assert!(tracker.check(1, true, &waiting, t0).is_none());

        // Hidden tab transitioning to Waiting notifies once.
        let n = tracker
            .check(2, false, &waiting, t0)
            .expect("background waiting notifies");
        assert_eq!(n.title, "auth-service (agy) · Permission");
        assert_eq!(n.body, "Allow cargo test?");

        // Repeated reports while still Waiting do not re-notify.
        assert!(tracker
            .check(2, false, &waiting, t0 + Duration::from_secs(1))
            .is_none());

        // Returning to Idle or Running never notifies.
        let idle = session(Status::Idle, None, None);
        assert!(tracker
            .check(2, false, &idle, t0 + Duration::from_secs(2))
            .is_none());

        // Rate-limited if transitioning again within MIN_NOTIFY_INTERVAL.
        let done = session(Status::Done, None, Some("All tests passed"));
        assert!(tracker
            .check(2, false, &done, t0 + Duration::from_secs(3))
            .is_none());

        // Fires once cooldown has elapsed.
        let n2 = tracker
            .check(2, false, &waiting, t0 + MIN_NOTIFY_INTERVAL)
            .expect("notifies after cooldown");
        assert_eq!(n2.title, "auth-service (agy) · Permission");
    }

    #[test]
    fn a_question_is_notified_without_its_text() {
        let mut tracker = NotificationTracker::default();
        let mut asking = session(
            Status::Waiting,
            Some(BlockKind::Permission),
            Some("Which sign-in?"),
        );
        asking.asking = true;
        let n = tracker
            .check(2, false, &asking, Instant::now())
            .expect("a hidden tab with a question notifies");
        assert_eq!(n.title, "auth-service (agy) · needs an answer");
        assert_eq!(n.body, "A question is waiting in the window");
    }

    /// A question is what the user has to know of at once (review of #474).
    #[test]
    fn a_question_soon_after_another_notice_is_notified() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let done = session(Status::Done, None, None);
        assert!(tracker.check(2, false, &done, t0).is_some());
        let mut asking = session(Status::Waiting, None, None);
        asking.asking = true;
        let n = tracker
            .check(2, false, &asking, t0 + Duration::from_secs(1))
            .expect("a question comes through");
        assert_eq!(n.title, "auth-service (agy) · needs an answer");

        // Between questions the limit stays, and for the others it does too.
        let idle = session(Status::Idle, None, None);
        let at = t0 + Duration::from_secs(2);
        assert!(tracker.check(2, false, &idle, at).is_none());
        assert!(tracker.check(2, false, &asking, at).is_none());
        assert!(tracker.check(2, false, &idle, at).is_none());
        assert!(tracker.check(2, false, &done, at).is_none());
    }

    #[test]
    fn unfocused_window_notifies_even_for_active_tab() {
        let mut tracker = NotificationTracker::default();
        tracker.set_window_focused(false);
        let t0 = Instant::now();
        let done = session(Status::Done, None, None);
        let n = tracker
            .check(0, true, &done, t0)
            .expect("unfocused active tab notifies");
        assert_eq!(n.title, "auth-service (agy) · Done");
        assert_eq!(n.body, "Session finished");
    }

    #[test]
    fn nonzero_exit_notifies_once_in_background() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let mut exited = session(Status::Idle, None, None);
        exited.exit = Some(ExitStatus::Code(2));
        let n = tracker
            .check(3, false, &exited, t0)
            .expect("non-zero exit should notify");
        assert_eq!(n.title, "auth-service (agy) · Exited");
        assert_eq!(n.body, "Session exited with code 2");

        // Duplicate wake with the same exit code does not notify again.
        assert!(tracker
            .check(3, false, &exited, t0 + Duration::from_secs(30))
            .is_none());
    }

    #[test]
    fn os_notifications_disabled_by_default_in_tests() {
        assert!(!os_notifications_enabled());
        assert!(app_is_active());
        NoopNotifier.send(&Notification {
            title: "t".into(),
            body: "b".into(),
        });
        assert_eq!(sanitize("a\x00b\nc"), "abc");

        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();

        // Signal exit notification.
        let mut sig_exit = session(Status::Idle, None, None);
        sig_exit.exit = Some(ExitStatus::Signal(15));
        let n = tracker.check(10, false, &sig_exit, t0).unwrap();
        assert_eq!(n.body, "Session exited by signal 15");

        // Waiting without block_kind or summary -> default body.
        let wait_plain = session(Status::Waiting, None, None);
        let n = tracker.check(11, false, &wait_plain, t0).unwrap();
        assert_eq!(n.title, "auth-service (agy) · Waiting");
        assert_eq!(n.body, "Waiting for reply");

        // Failed without summary -> default error body, then forget resets state.
        let failed = session(Status::Failed, None, None);
        let n = tracker.check(12, false, &failed, t0).unwrap();
        assert_eq!(n.title, "auth-service (agy) · Failed");
        assert_eq!(n.body, "Agent reported error");
        tracker.forget(12);
        let n2 = tracker.check(12, false, &failed, t0).unwrap();
        assert_eq!(n2.title, "auth-service (agy) · Failed");
    }

    fn agy(status: Status, kind: Option<BlockKind>) -> Session {
        session(status, kind, None)
    }

    /// A signed-in `agy` says this for about a second at its start (#414).
    #[test]
    fn a_sign_in_report_of_agy_that_is_replaced_raises_nothing() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let auth = agy(Status::Waiting, Some(BlockKind::Auth));
        assert_eq!(tracker.check(1, false, &auth, t0), None);
        let idle = agy(Status::Idle, None);
        let later = t0 + Duration::from_secs(1);
        assert_eq!(tracker.check(1, false, &idle, later), None);
        let late = t0 + Duration::from_secs(10);
        assert_eq!(tracker.check(1, false, &idle, late), None);
    }

    #[test]
    fn a_sign_in_report_of_agy_that_stays_notifies_once_after_5_seconds() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let auth = agy(Status::Waiting, Some(BlockKind::Auth));
        assert_eq!(tracker.check(1, false, &auth, t0), None);
        let early = t0 + Duration::from_millis(4999);
        assert_eq!(tracker.check(1, false, &auth, early), None);
        let due = t0 + Duration::from_secs(5);
        let note = tracker.check(1, false, &auth, due).expect("it stayed");
        assert_eq!(note.title, "auth-service (agy) · Auth");
        let late = t0 + Duration::from_secs(20);
        assert_eq!(tracker.check(1, false, &auth, late), None);
    }

    #[test]
    fn a_question_of_agy_behind_the_sign_in_report_notifies_at_once() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let auth = agy(Status::Waiting, Some(BlockKind::Auth));
        assert_eq!(tracker.check(1, false, &auth, t0), None);
        let asks = agy(Status::Waiting, Some(BlockKind::Permission));
        let soon = t0 + Duration::from_secs(1);
        let note = tracker.check(1, false, &asks, soon).expect("a question");
        assert_eq!(note.title, "auth-service (agy) · Permission");
    }

    /// The user sees the tab when the 5 seconds are over.
    #[test]
    fn a_sign_in_report_of_agy_on_the_tab_in_view_raises_nothing() {
        let mut tracker = NotificationTracker::default();
        let t0 = Instant::now();
        let auth = agy(Status::Waiting, Some(BlockKind::Auth));
        assert_eq!(tracker.check(1, false, &auth, t0), None);
        let due = t0 + Duration::from_secs(5);
        assert_eq!(tracker.check(1, true, &auth, due), None);
    }

    #[test]
    fn a_sign_in_report_of_another_agent_notifies_at_once() {
        let mut tracker = NotificationTracker::default();
        let mut auth = agy(Status::Waiting, Some(BlockKind::Auth));
        auth.program = Program::Codex;
        assert!(tracker.check(1, false, &auth, Instant::now()).is_some());
    }
}
