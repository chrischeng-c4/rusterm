//! Whether anybody can see a window of the app, as macOS says. While nobody
//! can, the screen of the tab in view is read less often. The rules are in
//! `docs/window-and-rustermd.md`, "A window that nobody sees".

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationDidBecomeActiveNotification,
    NSApplicationDidChangeOcclusionStateNotification, NSApplicationOcclusionState,
};
use objc2_foundation::NSNotificationCenter;

type Told = Box<dyn Fn(bool) + Send>;

struct Inner {
    seen: bool,
    told: Vec<Told>,
}

/// What macOS said last. Until it says something, the window counts as seen.
#[derive(Clone)]
pub struct Seen(Arc<Mutex<Inner>>);

impl Default for Seen {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            seen: true,
            told: Vec::new(),
        })))
    }
}

impl Seen {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// macOS said it. Everybody hears it, also when it is the same as before:
    /// a key can have shown meanwhile that the window is in use.
    pub fn set(&self, seen: bool) {
        let mut inner = self.lock();
        inner.seen = seen;
        inner.told.iter().for_each(|told| told(seen));
    }

    /// Calls `told` now, and each time that macOS says something. It must not
    /// wait and must not come back here.
    pub(crate) fn tell(&self, told: impl Fn(bool) + Send + 'static) {
        let mut inner = self.lock();
        told(inner.seen);
        inner.told.push(Box::new(told));
    }
}

thread_local! {
    static NEXT: RefCell<Option<Seen>> = const { RefCell::new(None) };
}

/// The next window of this thread goes by `seen`. One without it always counts
/// as seen.
pub fn tell_next_window(seen: &Seen) {
    NEXT.set(Some(seen.clone()));
}

/// What [`tell_next_window`] has left for this window, for one that looks
/// before [`of_this_window`] takes it.
pub(crate) fn of_the_next_window() -> Seen {
    NEXT.with_borrow(Clone::clone).unwrap_or_default()
}

/// What [`tell_next_window`] has left for this window.
pub(crate) fn of_this_window() -> Seen {
    NEXT.take().unwrap_or_default()
}

/// Has macOS tell `seen` for as long as the app runs. For the thread of the
/// window, and before its event loop runs.
pub fn watch(seen: &Seen) {
    follow(seen, any_window_is_seen);
}

/// The second message is for one of the first kind that was lost.
fn follow(seen: &Seen, look: fn() -> bool) {
    // SAFETY: the names belong to AppKit and live as long as the app.
    let names = unsafe {
        [
            NSApplicationDidChangeOcclusionStateNotification,
            NSApplicationDidBecomeActiveNotification,
        ]
    };
    for name in names {
        let seen = seen.clone();
        let heard = RcBlock::new(move |_| seen.set(look()));
        // SAFETY: no object is asked for. Without a queue the block runs on
        // the thread that sends the message, which is the main one for AppKit;
        // `Seen` may be used on any thread.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(name),
                None,
                None,
                &heard,
            )
        };
        // For as long as the app runs.
        std::mem::forget(observer);
    }
}

/// Whether any part of any window of the app can be seen, also of a dialog.
/// In doubt it can.
fn any_window_is_seen() -> bool {
    MainThreadMarker::new().is_none_or(|main| {
        let state = NSApplication::sharedApplication(main).occlusionState();
        state.contains(NSApplicationOcclusionState::Visible)
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    static SEEN: AtomicBool = AtomicBool::new(false);

    /// A test has no app, so it sends what macOS sends, and has its own answer
    /// to the question behind it.
    #[test]
    fn it_looks_again_each_time_that_macos_says_something() {
        let seen = Seen::default();
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&told);
        seen.tell(move |seen| heard.lock().unwrap().push(seen));
        follow(&seen, || SEEN.load(Ordering::SeqCst));
        assert_eq!(*told.lock().unwrap(), [true], "nobody has said anything");
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: the names belong to AppKit, and there is no object.
        unsafe {
            center.postNotificationName_object(
                NSApplicationDidChangeOcclusionStateNotification,
                None,
            );
            SEEN.store(true, Ordering::SeqCst);
            // The other message was lost.
            center.postNotificationName_object(NSApplicationDidBecomeActiveNotification, None);
        }
        assert_eq!(*told.lock().unwrap(), [true, false, true]);
    }

    /// The question to macOS is only allowed on the main thread.
    #[test]
    fn in_doubt_a_window_is_seen() {
        std::thread::spawn(|| assert!(any_window_is_seen()))
            .join()
            .unwrap();
    }
}
