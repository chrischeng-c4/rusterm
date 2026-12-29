//! Batch 3 RED unit tests for `StoreLock` acquisition-time cancel/deadline checks
//! and waiter/FD reclamation before the original lock holder releases.
//!
//! All tests use freshly created isolated temp directories under `crate::home::home()`
//! via atomic `fs::create_dir`, clean up only what they created, and coordinate
//! deterministically with channels/events (no flaky sleeps, no global FD counts).

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::{
    acquire_process_permit, clock_now, set_test_now, CancelFlag, LockTestPoint, LockWait,
    StoreError, StoreLock, TestHookGuard, TestNowGuard,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = crate::home::home();
        for _ in 0..1000 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("lock-red-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

/// Independent OS-level `flock(LOCK_EX)` holder that unlocks automatically on drop.
struct OsFlockHolder(Option<File>);

impl OsFlockHolder {
    fn acquire_nb(lock_path: &Path) -> Self {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)
            .expect("open independent lock file");
        // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            rc,
            0,
            "independent flock holder failed: {}",
            std::io::Error::last_os_error()
        );
        Self(Some(file))
    }

    fn try_lock_nb(lock_path: &Path) -> bool {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .expect("open lock file for probe");
        // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            true
        } else {
            false
        }
    }

    fn unlock(&mut self) {
        if let Some(file) = self.0.take() {
            // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
            unsafe {
                let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            drop(file);
        }
    }
}

impl Drop for OsFlockHolder {
    fn drop(&mut self) {
        self.unlock();
    }
}

#[test]
fn permit_acquired_after_cancel_rejects_and_releases_permit() {
    let temp = TempDir::new("permit-cancel");
    let lock_path = temp.path().join("handoff.lock");
    let cancel = CancelFlag::new();
    let cancel_hook = cancel.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_hook = fired.clone();
    let wait = LockWait::with_timeout(Duration::from_secs(2)).with_cancel(cancel);

    let _guard = TestHookGuard::install(Arc::new(move |pt| {
        if pt == LockTestPoint::AfterPermitAcquiredBeforeCheck
            && !fired_hook.swap(true, Ordering::SeqCst)
        {
            cancel_hook.cancel();
        }
    }));

    let res = acquire_process_permit(&lock_path, Instant::now() + wait.timeout, &wait);
    assert!(
        matches!(res, Err(StoreError::Cancelled(_))),
        "permit acquired after cancel must return Cancelled, got {}",
        if res.is_ok() {
            "Ok(ProcessPermit)".into()
        } else {
            format!("{:?}", res.err())
        }
    );
    assert!(fired.load(Ordering::SeqCst));

    // Permit must have been released so a normal request succeeds immediately.
    let ok = acquire_process_permit(
        &lock_path,
        Instant::now() + Duration::from_secs(1),
        &LockWait::with_timeout(Duration::from_secs(1)),
    );
    assert!(ok.is_ok(), "subsequent permit acquire must succeed");
}

#[test]
fn permit_acquired_after_deadline_rejects_and_releases_permit() {
    let temp = TempDir::new("permit-deadline");
    let lock_path = temp.path().join("handoff.lock");
    let deadline = Instant::now() + Duration::from_secs(5);
    let wait = LockWait::with_timeout(Duration::from_secs(5));
    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let _now_guard = TestNowGuard::capture();
    let _guard = TestHookGuard::install(Arc::new(move |pt| {
        if pt == LockTestPoint::AfterPermitAcquiredBeforeCheck
            && !hook_hit_c.swap(true, Ordering::SeqCst)
        {
            set_test_now(Some(deadline + Duration::from_millis(1)));
        }
    }));

    let res = acquire_process_permit(&lock_path, deadline, &wait);
    let clock_expired = clock_now() >= deadline;
    set_test_now(None);
    assert!(
        hook_hit.load(Ordering::SeqCst),
        "permit acquisition hook must fire"
    );
    assert!(
        clock_expired,
        "test clock must advance past deadline on the requesting thread"
    );
    assert!(
        matches!(res, Err(StoreError::Busy(_))),
        "permit acquired after deadline must return Busy, got {}",
        if res.is_ok() {
            "Ok(ProcessPermit)".into()
        } else {
            format!("{:?}", res.err())
        }
    );

    // Permit must remain free for subsequent callers.
    let ok = acquire_process_permit(
        &lock_path,
        Instant::now() + Duration::from_secs(1),
        &LockWait::with_timeout(Duration::from_secs(1)),
    );
    assert!(ok.is_ok(), "subsequent permit acquire must succeed");
}

#[test]
fn fast_path_cancel_after_flock_acquired_rejects_and_releases_lock() {
    let temp = TempDir::new("fast-cancel");
    let lock_path = temp.path().join("handoff.lock");
    let cancel = CancelFlag::new();
    let cancel_hook = cancel.clone();
    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let wait = LockWait::with_timeout(Duration::from_secs(2)).with_cancel(cancel);

    let _guard = TestHookGuard::install(Arc::new(move |pt| {
        if pt == LockTestPoint::AfterFastFlockAcquired && !hook_hit_c.swap(true, Ordering::SeqCst) {
            cancel_hook.cancel();
        }
    }));

    let ran_op = AtomicBool::new(false);
    let res = StoreLock::acquire_until(
        temp.path(),
        "handoff.lock",
        &wait,
        Instant::now() + wait.timeout,
    );
    if res.is_ok() {
        ran_op.store(true, Ordering::SeqCst);
    }
    drop(res);

    assert!(hook_hit.load(Ordering::SeqCst), "fast path hook must fire");
    assert!(
        !ran_op.load(Ordering::SeqCst),
        "fast path must reject with Cancelled when cancelled right after acquiring flock"
    );
    assert!(
        OsFlockHolder::try_lock_nb(&lock_path),
        "OS flock must be released after cancelled fast-path acquisition"
    );
}

#[test]
fn fast_path_deadline_after_flock_acquired_rejects_and_releases_lock() {
    let temp = TempDir::new("fast-deadline");
    let lock_path = temp.path().join("handoff.lock");
    let deadline = Instant::now() + Duration::from_secs(5);
    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let wait = LockWait::with_timeout(Duration::from_secs(5));
    let _now_guard = TestNowGuard::capture();

    let _guard = TestHookGuard::install(Arc::new(move |pt| {
        if pt == LockTestPoint::AfterFastFlockAcquired && !hook_hit_c.swap(true, Ordering::SeqCst) {
            set_test_now(Some(deadline + Duration::from_millis(1)));
        }
    }));

    let res = StoreLock::acquire_until(temp.path(), "handoff.lock", &wait, deadline);
    let clock_expired = clock_now() >= deadline;
    set_test_now(None);
    let is_busy = matches!(res, Err(StoreError::Busy(_)));
    drop(res);

    assert!(hook_hit.load(Ordering::SeqCst), "fast path hook must fire");
    assert!(
        clock_expired,
        "test clock must advance past deadline on the requesting thread"
    );
    assert!(
        is_busy,
        "fast path must reject with Busy when deadline already elapsed upon flock acquisition"
    );
    assert!(
        OsFlockHolder::try_lock_nb(&lock_path),
        "OS flock must be released after expired fast-path acquisition"
    );
}

#[test]
fn contended_path_cancel_after_flock_acquired_rejects_and_releases_lock() {
    let temp = TempDir::new("contended-cancel");
    let lock_path = temp.path().join("handoff.lock");
    let mut holder = OsFlockHolder::acquire_nb(&lock_path);

    let (spawned_tx, spawned_rx) = mpsc::sync_channel::<()>(1);
    let cancel = CancelFlag::new();
    let cancel_hook = cancel.clone();
    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
        LockTestPoint::HelperSpawned => {
            let _ = spawned_tx.try_send(());
        }
        LockTestPoint::AfterContendedFlockAcquired => {
            hook_hit_c.store(true, Ordering::SeqCst);
            cancel_hook.cancel();
        }
        _ => {}
    });

    let dir = temp.path().to_owned();
    let wait = LockWait::with_timeout(Duration::from_secs(3)).with_cancel(cancel);
    let waiter = std::thread::spawn(move || {
        let _guard = TestHookGuard::install(hook);
        let res =
            StoreLock::acquire_until(&dir, "handoff.lock", &wait, Instant::now() + wait.timeout);
        let is_cancelled = matches!(res, Err(StoreError::Cancelled(_)));
        drop(res);
        is_cancelled
    });

    spawned_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("helper must spawn under contention");
    holder.unlock();

    let is_cancelled = waiter.join().expect("waiter join");
    assert!(
        hook_hit.load(Ordering::SeqCst),
        "contended acquisition hook must fire"
    );
    assert!(
        is_cancelled,
        "contended path must return Cancelled when cancelled right after flock acquisition"
    );
    assert!(
        OsFlockHolder::try_lock_nb(&lock_path),
        "OS flock must be released after cancelled contended acquisition"
    );
}

#[test]
fn contended_path_deadline_after_flock_acquired_rejects_and_releases_lock() {
    let temp = TempDir::new("contended-deadline");
    let lock_path = temp.path().join("handoff.lock");
    let mut holder = OsFlockHolder::acquire_nb(&lock_path);

    let (spawned_tx, spawned_rx) = mpsc::sync_channel::<()>(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    let hook_hit = Arc::new(AtomicBool::new(false));
    let hook_hit_c = hook_hit.clone();
    let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
        LockTestPoint::HelperSpawned => {
            let _ = spawned_tx.try_send(());
        }
        LockTestPoint::AfterContendedFlockAcquired => {
            hook_hit_c.store(true, Ordering::SeqCst);
            set_test_now(Some(deadline + Duration::from_millis(1)));
        }
        _ => {}
    });

    let dir = temp.path().to_owned();
    let wait = LockWait::with_timeout(Duration::from_secs(5));
    let waiter = std::thread::spawn(move || {
        let _now_guard = TestNowGuard::capture();
        let _guard = TestHookGuard::install(hook);
        let res = StoreLock::acquire_until(&dir, "handoff.lock", &wait, deadline);
        let clock_expired = clock_now() >= deadline;
        let is_busy = matches!(res, Err(StoreError::Busy(_)));
        drop(res);
        (clock_expired, is_busy)
    });

    spawned_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("helper must spawn under contention");
    // Release well BEFORE deadline so the waiter actually acquires the OS lock
    // and reaches `AfterContendedFlockAcquired`, where the test clock expires.
    holder.unlock();

    let (clock_expired, is_busy) = waiter.join().expect("waiter join");
    assert!(
        hook_hit.load(Ordering::SeqCst),
        "contended acquisition hook must fire before verifying deadline"
    );
    assert!(
        clock_expired,
        "test clock must advance past deadline on the requesting thread"
    );
    assert!(
        is_busy,
        "contended path must return Busy when deadline elapsed upon flock acquisition"
    );
    assert!(
        OsFlockHolder::try_lock_nb(&lock_path),
        "OS flock must be released after expired contended acquisition"
    );
}

#[test]
fn waiting_cancel_reclaims_helper_before_holder_releases() {
    let temp = TempDir::new("wait-cancel-reclaim");
    let lock_path = temp.path().join("handoff.lock");
    let mut holder = OsFlockHolder::acquire_nb(&lock_path);

    let spawned_count = Arc::new(AtomicUsize::new(0));
    let exited_count = Arc::new(AtomicUsize::new(0));

    for attempt in 0..3 {
        let (spawned_tx, spawned_rx) = mpsc::sync_channel::<()>(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let sc = spawned_count.clone();
        let ec = exited_count.clone();
        let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
            LockTestPoint::HelperSpawned => {
                sc.fetch_add(1, Ordering::SeqCst);
                let _ = spawned_tx.try_send(());
            }
            LockTestPoint::HelperExited => {
                ec.fetch_add(1, Ordering::SeqCst);
                let _ = exited_tx.try_send(());
            }
            _ => {}
        });

        let cancel = CancelFlag::new();
        let cancel_trigger = cancel.clone();
        let dir = temp.path().to_owned();
        let wait = LockWait::with_timeout(Duration::from_secs(3)).with_cancel(cancel);
        let waiter = std::thread::spawn(move || {
            let _guard = TestHookGuard::install(hook);
            let res = StoreLock::acquire_until(
                &dir,
                "handoff.lock",
                &wait,
                Instant::now() + wait.timeout,
            );
            matches!(res, Err(StoreError::Cancelled(_)))
        });

        spawned_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("helper must spawn while holder holds OS lock");
        cancel_trigger.cancel();

        let is_cancelled = waiter.join().expect("waiter join");
        assert!(
            is_cancelled,
            "attempt {attempt}: waiter must return Cancelled"
        );

        // Holder STILL holds the OS lock here! The helper waiter must already be reclaimed.
        let reclaimed = exited_rx.recv_timeout(Duration::from_millis(250));
        if reclaimed.is_err() {
            // Ensure cleanup unlocks holder before panicking so no background thread hangs.
            holder.unlock();
            panic!(
                "attempt {attempt}: helper waiter was not reclaimed before holder released lock (spawned={}, exited={})",
                spawned_count.load(Ordering::SeqCst),
                exited_count.load(Ordering::SeqCst)
            );
        }
    }

    assert_eq!(
        spawned_count.load(Ordering::SeqCst),
        exited_count.load(Ordering::SeqCst),
        "repeated cancellations must not accumulate live helper waiters"
    );

    holder.unlock();
    let ok = StoreLock::acquire(
        temp.path(),
        "handoff.lock",
        &LockWait::with_timeout(Duration::from_secs(1)),
    );
    assert!(
        ok.is_ok(),
        "normal request must acquire after holder unlocks"
    );
}

#[test]
fn waiting_timeout_reclaims_helper_before_holder_releases() {
    let temp = TempDir::new("wait-timeout-reclaim");
    let lock_path = temp.path().join("handoff.lock");
    let mut holder = OsFlockHolder::acquire_nb(&lock_path);

    let (spawned_tx, spawned_rx) = mpsc::sync_channel::<()>(1);
    let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
    let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
        LockTestPoint::HelperSpawned => {
            let _ = spawned_tx.try_send(());
        }
        LockTestPoint::HelperExited => {
            let _ = exited_tx.try_send(());
        }
        _ => {}
    });

    let dir = temp.path().to_owned();
    let wait = LockWait::with_timeout(Duration::from_millis(60));
    let waiter = std::thread::spawn(move || {
        let _guard = TestHookGuard::install(hook);
        let res =
            StoreLock::acquire_until(&dir, "handoff.lock", &wait, Instant::now() + wait.timeout);
        matches!(res, Err(StoreError::Busy(_)))
    });

    spawned_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("helper must spawn while holder holds OS lock");

    let is_busy = waiter.join().expect("waiter join");
    assert!(is_busy, "waiter must return Busy on timeout");

    // Holder STILL holds the OS lock here! The helper waiter must already be reclaimed.
    let reclaimed = exited_rx.recv_timeout(Duration::from_millis(250));
    if reclaimed.is_err() {
        holder.unlock();
        panic!("helper waiter was not reclaimed on timeout before holder released OS lock");
    }

    holder.unlock();
    let ok = StoreLock::acquire(
        temp.path(),
        "handoff.lock",
        &LockWait::with_timeout(Duration::from_secs(1)),
    );
    assert!(
        ok.is_ok(),
        "normal request must acquire after holder unlocks"
    );
}
