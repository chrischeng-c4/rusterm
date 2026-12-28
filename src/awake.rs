//! Tells macOS that the app is at work, so that a hidden window is not held
//! back while an agent works or a command waits for its answer. When it is
//! held and why: `docs/app-nap.md`.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
use weave_reactive::effect;

use crate::control::ControlEnvelope;
use crate::sessions::Sessions;
use crate::{Rusterm, Shared as Ui, Status};

/// How long the activity is held after the last work.
pub const AFTER: Duration = Duration::from_secs(60);
/// How often to look whether `rustermd` is still there, while a program works.
pub(crate) const LOOK: Duration = Duration::from_secs(5);

/// What macOS is told. A test has a stand-in.
pub trait Activity: Send + 'static {
    /// May wait for macOS. Only the thread `awake` calls it.
    fn begin(&mut self);
    fn end(&mut self);
}

/// The activity of the real app.
#[derive(Default)]
pub struct MacOs(Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>);

// SAFETY: macOS allows an activity to be begun and ended on any thread, and
// nobody else has the token.
unsafe impl Send for MacOs {}

impl Activity for MacOs {
    fn begin(&mut self) {
        autoreleasepool(|_| {
            let reason = NSString::from_str("A program or a command is at work");
            let info = NSProcessInfo::processInfo();
            self.0 = Some(info.beginActivityWithOptions_reason(options(), &reason));
        });
    }

    fn end(&mut self) {
        if let Some(token) = self.0.take() {
            // SAFETY: the token is from `beginActivityWithOptions:reason:`.
            autoreleasepool(|_| unsafe { NSProcessInfo::processInfo().endActivity(&token) });
        }
    }
}

impl MacOs {
    #[cfg(test)]
    pub(crate) fn is_held(&self) -> bool {
        self.0.is_some()
    }
}

/// Without `LatencyCritical` macOS still holds the app back in part. Nothing
/// here keeps the Mac or the display from going to sleep.
pub(crate) fn options() -> NSActivityOptions {
    NSActivityOptions::UserInitiatedAllowingIdleSystemSleep | NSActivityOptions::LatencyCritical
}

thread_local! {
    static NEXT: RefCell<Option<(Box<dyn Activity>, Duration)>> = const { RefCell::new(None) };
}

/// The next window of this thread holds `activity` while there is work, and
/// for `after` longer. A window without one holds nothing.
pub fn hold_with(activity: impl Activity, after: Duration) {
    NEXT.set(Some((Box::new(activity), after)));
}

/// What the thread has to know. Only the last state counts, so nothing piles
/// up while macOS is late.
#[derive(Default)]
struct Notes {
    /// A program says that it works.
    programs: bool,
    /// One began to since the thread looked last. It can have stopped by now.
    program_began: bool,
    /// How many commands are in work.
    commands: usize,
    /// One began since the thread looked last. It can be over by now.
    command_began: bool,
    /// Whether `rustermd` is gone.
    gone: Option<Box<dyn Fn() -> bool + Send>>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    notes: Mutex<Notes>,
    changed: Condvar,
}

impl Shared {
    fn notes(&self) -> MutexGuard<'_, Notes> {
        self.notes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self, change: impl FnOnce(&mut Notes)) {
        change(&mut self.notes());
        self.changed.notify_all();
    }

    /// Holds the activity while there is work and for `after` longer.
    fn run(&self, mut activity: Box<dyn Activity>, after: Duration, look: Duration) {
        let (mut held, mut worked) = (false, false);
        let mut until = Instant::now();
        let mut notes = self.notes();
        while !notes.closed {
            let program_began = std::mem::take(&mut notes.program_began);
            let gone =
                (notes.programs || program_began) && notes.gone.as_ref().is_some_and(|gone| gone());
            let works = notes.commands > 0 || notes.programs && !gone;
            let began = std::mem::take(&mut notes.command_began) || program_began && !gone;
            let now = Instant::now();
            if works || began || worked {
                until = now + after;
            }
            worked = works;
            let left = until.saturating_duration_since(now);
            if held == left.is_zero() {
                // Without the lock: macOS can take a second for it.
                drop(notes);
                held = !held;
                match held {
                    true => activity.begin(),
                    false => activity.end(),
                }
                notes = self.notes();
                continue;
            }
            let rest = (held && !works).then_some(left);
            let look = notes.programs.then_some(look);
            notes = match rest.into_iter().chain(look).min() {
                Some(time) => {
                    let woken = self.changed.wait_timeout(notes, time);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let woken = self.changed.wait(notes);
                    woken.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
        drop(notes);
        if held {
            activity.end();
        }
    }
}

/// The activity of one window. It ends with it.
pub(crate) struct Awake(Commands);

/// Notes the commands of a window. Any thread can have it.
#[derive(Clone)]
pub(crate) struct Commands(Option<Arc<Shared>>);

/// A command in work. The activity is held until it is dropped.
pub(crate) struct InWork(Option<Arc<Shared>>);

impl Awake {
    /// What [`hold_with`] has left for this window.
    pub(crate) fn of_this_window() -> Self {
        match NEXT.take() {
            Some((activity, after)) => Self::start(activity, after, LOOK),
            None => Self(Commands(None)),
        }
    }

    pub(crate) fn start(activity: Box<dyn Activity>, after: Duration, look: Duration) -> Self {
        let shared = Arc::<Shared>::default();
        let own = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("awake".into())
            .spawn(move || own.run(activity, after, look));
        Self(Commands(thread.is_ok().then_some(shared)))
    }

    pub(crate) fn commands(&self) -> Commands {
        self.0.clone()
    }

    /// `gone` says whether `rustermd` is gone. It must not wait for anything.
    pub(crate) fn watch(&self, gone: impl Fn() -> bool + Send + 'static) {
        if let Some(shared) = &self.0 .0 {
            shared.note(|notes| notes.gone = Some(Box::new(gone)));
        }
    }

    /// Whether a program works in any tab.
    pub(crate) fn programs(&self, work: bool) {
        if let Some(shared) = &self.0 .0 {
            if shared.notes().programs != work {
                shared.note(|notes| {
                    notes.programs = work;
                    notes.program_began |= work;
                });
            }
        }
    }

    /// Follows the tabs of the window for as long as it is there.
    pub(crate) fn follow(self, (state, _): Ui, sessions: &Rc<Sessions>) {
        if self.0 .0.is_some() {
            self.watch(sessions.daemon_gone());
            effect(move || self.programs(state.with(Rusterm::is_at_work)));
        }
    }
}

/// Not waited for: macOS can be late, and ends it with the process anyway.
impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(shared) = &self.0 .0 {
            shared.note(|notes| notes.closed = true);
        }
    }
}

impl Commands {
    pub(crate) fn begin(&self) -> InWork {
        if let Some(shared) = &self.0 {
            shared.note(|notes| {
                notes.commands += 1;
                notes.command_began = true;
            });
        }
        InWork(self.0.clone())
    }

    /// Until the caller has its answer and nothing of the command is left. An
    /// interactive one can wait for the user for hours: only its start counts.
    pub(crate) fn keep(&self, envelope: &ControlEnvelope) {
        let work = self.begin();
        if envelope.tty_client.is_none() {
            envelope.call.keep(work);
        }
    }
}

impl Drop for InWork {
    fn drop(&mut self) {
        if let Some(shared) = &self.0 {
            shared.note(|notes| notes.commands -= 1);
        }
    }
}

impl fmt::Debug for InWork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InWork")
    }
}

impl Rusterm {
    /// Whether a program in any tab of any profile says that it works, or a
    /// text waits for one. Its command was answered long ago.
    pub(crate) fn is_at_work(&self) -> bool {
        if self.awaited.values().any(|text| !text.is_idle()) {
            return true;
        }
        let workspaces = self.profiles.iter().flat_map(|p| &p.workspaces);
        workspaces.flat_map(|w| &w.sessions).any(|tab| {
            tab.live.is_some()
                && tab.exit.is_none()
                && tab.shown_status() == Status::Running
                && !tab.restored_status_pending
                // Its status says only that it is there: it can wait for a
                // password, or for the browser of a sign-in.
                && tab.tty_parent.is_none()
        })
    }
}
