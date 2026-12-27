//! For the measurements of #453: what one thread of this process used, as the
//! kernel says it.

use std::ffi::{c_int, CStr};
use std::mem::{size_of, zeroed};
use std::time::Duration;

const PROC_PIDLISTTHREADS: c_int = 6;

/// User and system time of the threads whose name is `name`. A name that the
/// kernel cut off matches its beginning.
pub(crate) fn of_threads(name: &str) -> (Duration, Duration) {
    let pid = c_int::try_from(std::process::id()).expect("a pid");
    let mut handles = [0u64; 512];
    // SAFETY: the buffer and its size.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDLISTTHREADS,
            0,
            handles.as_mut_ptr().cast(),
            size_of::<[u64; 512]>() as c_int,
        )
    };
    let count = usize::try_from(bytes).unwrap_or(0) / size_of::<u64>();
    let (mut user, mut system) = (0, 0);
    for &handle in &handles[..count] {
        // SAFETY: an all-zero `proc_threadinfo` is valid, and its size is passed.
        let info = unsafe {
            let mut info: libc::proc_threadinfo = zeroed();
            let size = size_of::<libc::proc_threadinfo>() as c_int;
            let read = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                handle,
                (&raw mut info).cast(),
                size,
            );
            (read == size).then_some(info)
        };
        let Some(info) = info else { continue };
        // SAFETY: the kernel ends the name with a zero.
        let found = unsafe { CStr::from_ptr(info.pth_name.as_ptr()) };
        if !found.to_bytes().is_empty() && name.as_bytes().starts_with(found.to_bytes()) {
            user += info.pth_user_time;
            system += info.pth_system_time;
        }
    }
    (Duration::from_nanos(user), Duration::from_nanos(system))
}

/// The processor time of this thread alone.
pub(crate) fn of_this_thread() -> Duration {
    // SAFETY: an all-zero `timespec` is valid.
    unsafe {
        let mut now: libc::timespec = zeroed();
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now);
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }
}

/// What one call of `run` uses, in the middle of `times` calls.
pub(crate) fn one(times: u32, mut run: impl FnMut()) -> Duration {
    let mut all: Vec<Duration> = (0..times)
        .map(|_| {
            let before = of_this_thread();
            run();
            of_this_thread().saturating_sub(before)
        })
        .collect();
    all.sort();
    all[all.len() / 2]
}
