//! What the program of a tab did while the echo of a key was late (#478).
//! See `docs/slow-record.md`.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::Duration;

/// Two looks that are closer say nothing of the time before them.
const LEAST: Duration = Duration::from_millis(50);

/// A program and what it used so far.
#[derive(Clone, Copy)]
pub(crate) struct Used {
    pub(crate) pid: i32,
    /// Its time on a processor.
    pub(crate) ran: Duration,
    /// Its time on a processor or in the line for one.
    pub(crate) ready: Duration,
    /// When it began, on the clock of [`Sample::taken`].
    pub(crate) born: Duration,
}

/// The job in the front of a terminal at one moment.
pub(crate) struct Sample {
    pub(crate) members: Vec<Used>,
    /// Bytes that were typed and that nobody has read.
    pub(crate) unread: usize,
    /// When the look began, since the start of the Mac.
    pub(crate) taken: Duration,
}

pub(crate) struct Verdict {
    pub(crate) was: &'static str,
    pub(crate) ran: Duration,
    pub(crate) waited: Duration,
}

/// The program of a tab and the job in the front of its terminal, with what
/// waits there to be read. `None` when macOS does not say, as of a program of
/// another user, also one in the job, as with `sudo`. Asks the system some times, and changes nothing.
pub(crate) fn sample(program: u32) -> Option<Sample> {
    let program = i32::try_from(program).ok().filter(|&pid| pid > 1)?;
    let info = bsd_info(program)?;
    let unread = unread(info.e_tdev)?;
    let mut front = [0 as libc::pid_t; 256];
    let group = i32::try_from(info.e_tpgid).unwrap_or_default();
    let count = if group > 1 {
        // SAFETY: the size given is that of the buffer.
        unsafe {
            libc::proc_listpgrppids(
                group,
                front.as_mut_ptr().cast(),
                std::mem::size_of_val(&front) as libc::c_int,
            )
        }
    } else {
        0
    };
    let count = usize::try_from(count).unwrap_or(0).min(front.len());
    // The program itself is always counted, so that the end of a job does not
    // leave a shell whose whole life counts as new.
    let job = front[..count].iter().copied();
    let job = job.filter(|&pid| pid > 0 && pid != program);
    let timebase = timebase();
    let mut members = Vec::new();
    for pid in std::iter::once(program).chain(job) {
        match used(pid, timebase) {
            Ok(found) => members.push(found),
            // It ended since it was listed.
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            // Without it the others would look as if they were all.
            Err(_) => return None,
        }
    }
    let taken = Duration::ZERO;
    (!members.is_empty()).then_some(Sample {
        members,
        unread,
        taken,
    })
}

/// The processes of the group, when all of them fit into `most`.
pub(crate) fn listed(group: libc::pid_t, most: usize) -> Option<Vec<libc::pid_t>> {
    let mut found = vec![0 as libc::pid_t; most];
    // SAFETY: the size given is that of the buffer.
    let count = unsafe {
        libc::proc_listpgrppids(
            group,
            found.as_mut_ptr().cast(),
            std::mem::size_of_val(found.as_slice()) as libc::c_int,
        )
    };
    found.truncate(usize::try_from(count).unwrap_or(0).min(most));
    Some(found)
}

fn bsd_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and the size given is its.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let at = std::ptr::from_mut(&mut info).cast();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, at, size);
        (read == size).then_some(info)
    }
}

/// How many typed bytes wait in the terminal of this device. It is opened a
/// second time for that: `rustermd` keeps it open, so this is not the last
/// close of it.
fn unread(device: u32) -> Option<usize> {
    // All bits set is no device.
    let device = (device != u32::MAX).then_some(device as libc::dev_t)?;
    let mut name = [0 as libc::c_char; 64];
    // SAFETY: the length given is that of the buffer, and a name that comes
    // back ends with a zero.
    let name = unsafe {
        let found = devname_r(device, libc::S_IFCHR, name.as_mut_ptr(), name.len() as _);
        if found.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(name.as_ptr())
    };
    let name = name.to_str().ok().filter(|name| name.starts_with("ttys"))?;
    let terminal = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(format!("/dev/{name}"))
        .ok()?;
    let mut waiting: libc::c_int = 0;
    // SAFETY: the fd is open and FIONREAD writes one `int`.
    let asked = unsafe { libc::ioctl(terminal.as_raw_fd(), libc::FIONREAD, &mut waiting) };
    usize::try_from(waiting).ok().filter(|_| asked == 0)
}

extern "C" {
    fn devname_r(
        device: libc::dev_t,
        kind: libc::mode_t,
        buffer: *mut libc::c_char,
        length: libc::c_int,
    ) -> *mut libc::c_char;
}

/// The unit of the times of `proc_pid_rusage`, in nanoseconds, as a fraction.
#[allow(deprecated)]
fn timebase() -> (u64, u64) {
    let mut info = libc::mach_timebase_info_data_t { numer: 0, denom: 0 };
    // SAFETY: the call writes the two numbers.
    let found = unsafe { libc::mach_timebase_info(&mut info) };
    if found == 0 && info.denom > 0 {
        (info.numer.into(), info.denom.into())
    } else {
        (1, 1)
    }
}

fn used(pid: libc::pid_t, (numer, denom): (u64, u64)) -> io::Result<Used> {
    // SAFETY: the structure is plain data, and the flavor names it.
    let info = unsafe {
        let mut info: libc::rusage_info_v4 = std::mem::zeroed();
        let at = std::ptr::from_mut(&mut info).cast();
        if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, at) != 0 {
            return Err(io::Error::last_os_error());
        }
        info
    };
    let time = |units: u64| {
        let ns = u128::from(units) * u128::from(numer) / u128::from(denom);
        Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
    };
    Ok(Used {
        pid,
        ran: time(info.ri_user_time.saturating_add(info.ri_system_time)),
        ready: time(info.ri_runnable_time),
        born: Duration::ZERO,
    })
}

/// What the job did in the `looked` time between two samples. Whether input
/// waited is what the first one says.
pub(crate) fn verdict(before: &Sample, after: &Sample, looked: Duration) -> Option<Verdict> {
    if looked < LEAST {
        return None;
    }
    let mut ran = Duration::ZERO;
    let mut ready = Duration::ZERO;
    for now in &after.members {
        let then = before.members.iter().find(|then| then.pid == now.pid);
        let (ran_then, ready_then) = then.map_or_else(Default::default, |t| (t.ran, t.ready));
        ran += now.ran.saturating_sub(ran_then);
        ready += now.ready.saturating_sub(ready_then);
    }
    // The time in the line includes the time on the processor.
    let waited = ready.saturating_sub(ran);
    let was = if before.unread > 0 {
        "not read"
    } else if ran + waited < looked / 4 {
        "idle"
    } else if waited > ran {
        "waited"
    } else {
        "ran"
    };
    Some(Verdict { was, ran, waited })
}
