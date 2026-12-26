//! The start of the threads that a window cannot do without. A test refuses
//! one of them here, as a Mac at its limit of threads does (#355).

use std::io;
use std::thread;

/// Starts the thread `name`, which runs `body` and is not waited for.
pub(crate) fn start(name: &str, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    #[cfg(test)]
    let body = refusal::watch(name, body)?;
    thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(drop)
}

/// For a test, on its own thread: nothing is refused on another one.
#[cfg(test)]
pub(crate) mod refusal {
    use std::cell::RefCell;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    thread_local! {
        static REFUSED: RefCell<Option<(&'static str, Arc<AtomicUsize>)>> =
            const { RefCell::new(None) };
    }

    /// Ends the refusal when it goes.
    pub(crate) struct Refused(Arc<AtomicUsize>);

    impl Refused {
        /// How many of the threads that were started run still.
        pub(crate) fn running(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Drop for Refused {
        fn drop(&mut self) {
            REFUSED.set(None);
        }
    }

    /// From now on no thread `name` starts from this thread.
    pub(crate) fn of(name: &'static str) -> Refused {
        let running = Arc::<AtomicUsize>::default();
        REFUSED.set(Some((name, Arc::clone(&running))));
        Refused(running)
    }

    pub(super) fn watch(
        name: &str,
        body: impl FnOnce() + Send + 'static,
    ) -> io::Result<Box<dyn FnOnce() + Send>> {
        let Some((refused, running)) = REFUSED.with_borrow(Clone::clone) else {
            return Ok(Box::new(body));
        };
        if name == refused {
            // What macOS says at the limit.
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        running.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(move || {
            body();
            running.fetch_sub(1, Ordering::SeqCst);
        }))
    }
}
