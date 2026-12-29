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
    acquire_process_permit, clock_now, process_lock_for, set_test_now, CancelFlag, LockTestPoint,
    LockWait, StoreError, StoreLock, TestHookGuard, TestNowGuard,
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
        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(1);
        let contended_once = Arc::new(AtomicBool::new(false));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let sc = spawned_count.clone();
        let ec = exited_count.clone();
        let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
            LockTestPoint::HelperSpawned => {
                sc.fetch_add(1, Ordering::SeqCst);
            }
            LockTestPoint::HelperContendedFlock => {
                if !contended_once.swap(true, Ordering::SeqCst) {
                    let _ = contended_tx.try_send(());
                }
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

        contended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("helper must open FD and contend on OS flock before cancel");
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

    let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(1);
    let contended_once = Arc::new(AtomicBool::new(false));
    let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
    let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
        LockTestPoint::HelperContendedFlock => {
            if !contended_once.swap(true, Ordering::SeqCst) {
                let _ = contended_tx.try_send(());
            }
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

    contended_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("helper must open FD and contend on OS flock");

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

#[test]
fn in_process_waiters_acquire_in_fifo_order_no_barging() {
    let temp = TempDir::new("inproc-fifo");
    let lock_path = temp.path().join("handoff.lock");
    let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

    // Hold permit p0 so A, B, and C all enqueue deterministically before release.
    let p0 = acquire_process_permit(
        &lock_path,
        Instant::now() + Duration::from_secs(2),
        &LockWait::with_timeout(Duration::from_secs(2)),
    )
    .expect("p0");

    let mut handles = Vec::new();
    for label in ["A", "B", "C"] {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let entered_once = Arc::new(AtomicBool::new(false));
        let entered_once_c = entered_once.clone();
        let hook: Arc<super::LockTestHook> = Arc::new(move |pt| {
            if pt == LockTestPoint::PermitWaitEntered
                && !entered_once_c.swap(true, Ordering::SeqCst)
            {
                let _ = entered_tx.try_send(());
            }
        });
        let lp = lock_path.clone();
        let order_c = order.clone();
        let h = std::thread::spawn(move || {
            let _guard = TestHookGuard::install(hook);
            let permit = acquire_process_permit(
                &lp,
                Instant::now() + Duration::from_secs(3),
                &LockWait::with_timeout(Duration::from_secs(3)),
            )
            .expect("queued permit");
            order_c.lock().expect("order lock").push(label);
            drop(permit);
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("waiter must enter permit queue");
        handles.push(h);
    }

    drop(p0);
    for h in handles {
        h.join().expect("waiter join");
    }
    let got = order.lock().expect("order lock").clone();
    assert_eq!(
        got,
        vec!["A", "B", "C"],
        "in-process waiters must acquire strictly in FIFO arrival order without barging"
    );
}

#[test]
fn in_process_cancelled_waiter_does_not_block_next_waiter() {
    let temp = TempDir::new("inproc-cancel-next");
    let lock_path = temp.path().join("handoff.lock");

    let p0 = acquire_process_permit(
        &lock_path,
        Instant::now() + Duration::from_secs(2),
        &LockWait::with_timeout(Duration::from_secs(2)),
    )
    .expect("p0");

    let (a_tx, a_rx) = mpsc::sync_channel::<()>(1);
    let a_once = Arc::new(AtomicBool::new(false));
    let a_once_c = a_once.clone();
    let cancel_a = CancelFlag::new();
    let cancel_a_trigger = cancel_a.clone();
    let hook_a: Arc<super::LockTestHook> = Arc::new(move |pt| {
        if pt == LockTestPoint::PermitWaitEntered && !a_once_c.swap(true, Ordering::SeqCst) {
            let _ = a_tx.try_send(());
        }
    });
    let lp_a = lock_path.clone();
    let ta = std::thread::spawn(move || {
        let _guard = TestHookGuard::install(hook_a);
        let wait = LockWait::with_timeout(Duration::from_secs(3)).with_cancel(cancel_a);
        let res = acquire_process_permit(&lp_a, Instant::now() + wait.timeout, &wait);
        matches!(res, Err(StoreError::Cancelled(_)))
    });
    a_rx.recv_timeout(Duration::from_secs(2))
        .expect("waiter A must enqueue");

    let (b_tx, b_rx) = mpsc::sync_channel::<()>(1);
    let b_once = Arc::new(AtomicBool::new(false));
    let b_once_c = b_once.clone();
    let hook_b: Arc<super::LockTestHook> = Arc::new(move |pt| {
        if pt == LockTestPoint::PermitWaitEntered && !b_once_c.swap(true, Ordering::SeqCst) {
            let _ = b_tx.try_send(());
        }
    });
    let lp_b = lock_path.clone();
    let tb = std::thread::spawn(move || {
        let _guard = TestHookGuard::install(hook_b);
        let wait = LockWait::with_timeout(Duration::from_secs(3));
        acquire_process_permit(&lp_b, Instant::now() + wait.timeout, &wait).is_ok()
    });
    b_rx.recv_timeout(Duration::from_secs(2))
        .expect("waiter B must enqueue");

    cancel_a_trigger.cancel();
    assert!(
        ta.join().expect("join A"),
        "cancelled waiter A must return Cancelled while p0 is still held"
    );

    drop(p0);
    assert!(
        tb.join().expect("join B"),
        "waiter B must acquire cleanly after A is cancelled"
    );
}

#[test]
fn in_process_new_request_cannot_barge_ahead_of_queued_waiters() {
    let temp = TempDir::new("inproc-no-barge");
    let lock_path = temp.path().join("handoff.lock");
    let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

    // Hold permit p0 so A, B, and C are all queued before release.
    let p0 = acquire_process_permit(
        &lock_path,
        Instant::now() + Duration::from_secs(2),
        &LockWait::with_timeout(Duration::from_secs(2)),
    )
    .expect("p0");

    // Release gate so queued A/B/C pause OUTSIDE the mutex after waking (including 10ms
    // spurious/timeout wakes) until newcomer D has deterministically attempted to acquire.
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    struct GateRelease(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for GateRelease {
        fn drop(&mut self) {
            let (m, cv) = &*self.0;
            let mut open = m.lock().unwrap_or_else(|p| p.into_inner());
            *open = true;
            cv.notify_all();
        }
    }
    let gate_release = GateRelease(gate.clone());

    let mut handles = Vec::new();
    for label in ["A", "B", "C"] {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let entered_once = Arc::new(AtomicBool::new(false));
        let entered_once_c = entered_once.clone();
        let gate_c = gate.clone();
        let hook: Arc<super::LockTestHook> = Arc::new(move |pt| match pt {
            LockTestPoint::PermitWaitEntered => {
                if !entered_once_c.swap(true, Ordering::SeqCst) {
                    let _ = entered_tx.try_send(());
                }
            }
            LockTestPoint::PermitAfterWakeBeforeRetry => {
                let (m, cv) = &*gate_c;
                let mut open = m.lock().unwrap_or_else(|p| p.into_inner());
                let deadline = Instant::now() + Duration::from_secs(3);
                while !*open {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, _) = cv
                        .wait_timeout(open, deadline - now)
                        .unwrap_or_else(|p| p.into_inner());
                    open = next;
                }
            }
            _ => {}
        });
        let lp = lock_path.clone();
        let order_c = order.clone();
        let h = std::thread::spawn(move || {
            let _guard = TestHookGuard::install(hook);
            let permit = acquire_process_permit(
                &lp,
                Instant::now() + Duration::from_secs(3),
                &LockWait::with_timeout(Duration::from_secs(3)),
            )
            .expect("queued permit");
            order_c.lock().expect("order lock").push(label);
            drop(permit);
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("waiter must enter permit queue");
        handles.push(h);
    }

    // Controlled interleaving: drop p0 while A/B/C are held outside the mutex by `gate`,
    // launch newcomer D on its own thread, wait until D either acquires (buggy non-FIFO)
    // OR enters the wait queue (FIFO), then open `gate` so A/B/C finish.
    drop(p0);
    let (d_ready_tx, d_ready_rx) = mpsc::sync_channel::<()>(1);
    let d_ready_once = Arc::new(AtomicBool::new(false));
    let d_ready_tx_hook = d_ready_tx.clone();
    let d_ready_once_hook = d_ready_once.clone();
    let d_hook: Arc<super::LockTestHook> = Arc::new(move |pt| {
        if pt == LockTestPoint::PermitWaitEntered && !d_ready_once_hook.swap(true, Ordering::SeqCst)
        {
            let _ = d_ready_tx_hook.try_send(());
        }
    });
    let lp_d = lock_path.clone();
    let order_d = order.clone();
    let d_handle = std::thread::spawn(move || {
        let _guard = TestHookGuard::install(d_hook);
        let permit_d = acquire_process_permit(
            &lp_d,
            Instant::now() + Duration::from_secs(3),
            &LockWait::with_timeout(Duration::from_secs(3)),
        )
        .expect("newcomer D permit");
        order_d.lock().expect("order lock").push("D");
        if !d_ready_once.swap(true, Ordering::SeqCst) {
            let _ = d_ready_tx.try_send(());
        }
        drop(permit_d);
    });
    d_ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("newcomer D must attempt or enqueue");
    drop(gate_release);
    d_handle.join().expect("newcomer D join");
    for h in handles {
        h.join().expect("waiter join");
    }

    let got = order.lock().expect("order lock").clone();
    assert_eq!(
        got,
        vec!["A", "B", "C", "D"],
        "newcomer D must not barge ahead of already-queued A/B/C"
    );
}

#[test]
fn process_lock_for_shares_queue_across_alias_parent_before_and_after_file_creation() {
    let temp = TempDir::new("alias-queue");
    let real_dir = temp.path().join("real-dir");
    fs::create_dir(&real_dir).expect("mkdir real-dir");
    let alias_dir = temp.path().join("alias-dir");
    std::os::unix::fs::symlink(&real_dir, &alias_dir).expect("symlink alias-dir");

    let real_lock = real_dir.join("handoff.lock");
    let alias_lock = alias_dir.join("handoff.lock");
    assert!(!real_lock.exists(), "lock file must not exist yet");

    // Before creation, real and alias parent paths must still share the exact same FIFO queue.
    let q_real_before = process_lock_for(&real_lock);
    let q_alias_before = process_lock_for(&alias_lock);
    assert!(
        Arc::ptr_eq(&q_real_before, &q_alias_before),
        "real and alias parent paths must share one FIFO queue before lock file exists"
    );

    // After creation, both paths must continue resolving to that same queue entry.
    fs::write(&real_lock, b"").expect("create lock file");
    let q_real_after = process_lock_for(&real_lock);
    let q_alias_after = process_lock_for(&alias_lock);
    assert!(
        Arc::ptr_eq(&q_real_before, &q_real_after),
        "queue identity must remain the same after lock file creation"
    );
    assert!(
        Arc::ptr_eq(&q_real_before, &q_alias_after),
        "alias path must resolve to the same queue after lock file creation"
    );
}
