//! Deadline-bounded, cancellable in-process and cross-process store locking.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::error::StoreError;
use super::fs::{ensure_private_dir, ensure_private_file};

/// Cooperative cancellation token checked while waiting for locks, immediately
/// upon lock acquisition, and between retries.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Wait policy for acquiring a [`StoreLock`] or retrying busy operations.
#[derive(Clone, Debug)]
pub struct LockWait {
    pub timeout: Duration,
    pub cancel: Option<CancelFlag>,
}

impl Default for LockWait {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            cancel: None,
        }
    }
}

impl LockWait {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: CancelFlag) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn check_cancelled(&self) -> Result<(), StoreError> {
        if self.cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
            return Err(StoreError::Cancelled("store operation cancelled".into()));
        }
        Ok(())
    }
}

struct ProcessLockEntry {
    held: Mutex<bool>,
    cv: Condvar,
}

struct ProcessPermit {
    entry: Arc<ProcessLockEntry>,
}

impl Drop for ProcessPermit {
    fn drop(&mut self) {
        let mut held = self
            .entry
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *held = false;
        self.entry.cv.notify_one();
    }
}

fn process_lock_for(path: &Path) -> Arc<ProcessLockEntry> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Arc<ProcessLockEntry>>>> = OnceLock::new();
    let map = MAP.get_or_init(|| Mutex::new(HashMap::new()));
    let key = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            Arc::new(ProcessLockEntry {
                held: Mutex::new(false),
                cv: Condvar::new(),
            })
        })
        .clone()
}

#[cfg(test)]
#[path = "lock_tests.rs"]
mod lock_tests;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LockTestPoint {
    AfterPermitAcquiredBeforeCheck,
    AfterFastFlockAcquired,
    AfterContendedFlockAcquired,
    HelperSpawned,
    HelperExited,
}

#[cfg(test)]
pub(super) type LockTestHook = dyn Fn(LockTestPoint) + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static TEST_HOOK: std::cell::RefCell<Option<Arc<LockTestHook>>> = const { std::cell::RefCell::new(None) };
    static TEST_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn set_test_now(now: Option<Instant>) {
    TEST_NOW.with(|slot| slot.set(now));
}

#[cfg(test)]
pub(super) struct TestNowGuard(Option<Instant>);

#[cfg(test)]
impl TestNowGuard {
    pub(super) fn capture() -> Self {
        Self(TEST_NOW.with(|slot| slot.get()))
    }
}

#[cfg(test)]
impl Drop for TestNowGuard {
    fn drop(&mut self) {
        TEST_NOW.with(|slot| slot.set(self.0));
    }
}

pub(super) fn clock_now() -> Instant {
    #[cfg(test)]
    {
        if let Some(t) = TEST_NOW.with(|slot| slot.get()) {
            return t;
        }
    }
    Instant::now()
}

#[cfg(test)]
pub(super) fn current_test_hook() -> Option<Arc<LockTestHook>> {
    TEST_HOOK.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
pub(super) fn fire_test_hook(hook: &Option<Arc<LockTestHook>>, point: LockTestPoint) {
    if let Some(ref f) = hook {
        f(point);
    }
}

#[cfg(test)]
pub(super) struct TestHookGuard(Option<Arc<LockTestHook>>);

#[cfg(test)]
impl TestHookGuard {
    pub(super) fn install(hook: Arc<LockTestHook>) -> Self {
        let prev = TEST_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for TestHookGuard {
    fn drop(&mut self) {
        TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

fn acquire_process_permit(
    path: &Path,
    deadline: Instant,
    wait: &LockWait,
) -> Result<ProcessPermit, StoreError> {
    #[cfg(test)]
    let hook = current_test_hook();
    let entry = process_lock_for(path);
    let mut held = entry
        .held
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *held {
        wait.check_cancelled()?;
        let now = clock_now();
        if now >= deadline {
            return Err(StoreError::Busy("in-process store lock busy".into()));
        }
        let slice = (deadline - now).min(Duration::from_millis(10));
        let (next, _) = entry
            .cv
            .wait_timeout(held, slice)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held = next;
    }
    #[cfg(test)]
    fire_test_hook(&hook, LockTestPoint::AfterPermitAcquiredBeforeCheck);
    wait.check_cancelled()?;
    *held = true;
    drop(held);
    Ok(ProcessPermit { entry })
}

fn map_open_error(ctx: &str, err: std::io::Error) -> StoreError {
    if err.raw_os_error() == Some(libc::ELOOP) {
        StoreError::Forbidden(format!("{ctx}: symlink refused"))
    } else {
        StoreError::Io(format!("{ctx}: {err}"))
    }
}

struct FlockWaitState {
    abandoned: bool,
    result: Option<Result<File, StoreError>>,
}

fn open_lock_file(lock_path: &Path) -> Result<File, StoreError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)
        .map_err(|e| map_open_error("open lock file", e))?;
    ensure_private_file(lock_path)?;
    Ok(file)
}

fn unlock_flock(file: &File) {
    // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
    unsafe {
        let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

/// Guard holding both an in-process permit and an OS-level `flock` on a fixed lock file.
pub struct StoreLock {
    file: File,
    _permit: ProcessPermit,
}

impl StoreLock {
    pub fn acquire(dir: &Path, lock_file: &str, wait: &LockWait) -> Result<Self, StoreError> {
        Self::acquire_until(dir, lock_file, wait, clock_now() + wait.timeout)
    }

    pub fn acquire_until(
        dir: &Path,
        lock_file: &str,
        wait: &LockWait,
        deadline: Instant,
    ) -> Result<Self, StoreError> {
        wait.check_cancelled()?;
        #[cfg(test)]
        let hook = current_test_hook();
        ensure_private_dir(dir)?;
        let lock_path = dir.join(lock_file);
        let permit = acquire_process_permit(&lock_path, deadline, wait)?;
        let file = open_lock_file(&lock_path)?;

        // Fast path: non-blocking attempt avoids spawning a waiter thread when uncontended.
        // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            #[cfg(test)]
            fire_test_hook(&hook, LockTestPoint::AfterFastFlockAcquired);
            return Ok(Self {
                file,
                _permit: permit,
            });
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN)
        {
            return Err(StoreError::Io(format!("flock lock file: {err}")));
        }
        drop(file);

        // Contended path: use a kernel-queued blocking `flock(LOCK_EX)` on a helper thread
        // so waiters are woken fairly without spinning/starving, while still honoring
        // `deadline` and cooperative `CancelFlag`.
        let state = Arc::new((
            Mutex::new(FlockWaitState {
                abandoned: false,
                result: None,
            }),
            Condvar::new(),
        ));
        let state_bg = state.clone();
        let path_bg = lock_path;
        #[cfg(test)]
        let hook_bg = hook.clone();
        std::thread::Builder::new()
            .name("local-store-flock".into())
            .spawn(move || {
                #[cfg(test)]
                struct ExitNotifier(Option<Arc<LockTestHook>>);
                #[cfg(test)]
                impl Drop for ExitNotifier {
                    fn drop(&mut self) {
                        fire_test_hook(&self.0, LockTestPoint::HelperExited);
                    }
                }
                #[cfg(test)]
                fire_test_hook(&hook_bg, LockTestPoint::HelperSpawned);
                #[cfg(test)]
                let _exit = ExitNotifier(hook_bg);
                let res = (|| -> Result<File, StoreError> {
                    let f = open_lock_file(&path_bg)?;
                    loop {
                        // SAFETY: `f.as_raw_fd()` is a valid open descriptor owned by `f`.
                        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
                        if rc == 0 {
                            return Ok(f);
                        }
                        let e = std::io::Error::last_os_error();
                        if e.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(StoreError::Io(format!("flock lock file: {e}")));
                    }
                })();
                let (lock, cv) = &*state_bg;
                let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                if guard.abandoned {
                    if let Ok(f) = res {
                        unlock_flock(&f);
                        drop(f);
                    }
                    return;
                }
                guard.result = Some(res);
                cv.notify_one();
            })
            .map_err(|e| StoreError::Io(format!("spawn flock waiter: {e}")))?;

        let (lock, cv) = &*state;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(res) = guard.result.take() {
                drop(guard);
                let file = res?;
                #[cfg(test)]
                fire_test_hook(&hook, LockTestPoint::AfterContendedFlockAcquired);
                return Ok(Self {
                    file,
                    _permit: permit,
                });
            }
            if let Err(cancel_err) = wait.check_cancelled() {
                guard.abandoned = true;
                return Err(cancel_err);
            }
            let now = clock_now();
            if now >= deadline {
                guard.abandoned = true;
                return Err(StoreError::Busy(
                    "store lock busy (deadline elapsed)".into(),
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(10));
            let (next, _) = cv
                .wait_timeout(guard, slice)
                .unwrap_or_else(|p| p.into_inner());
            guard = next;
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        unlock_flock(&self.file);
    }
}
