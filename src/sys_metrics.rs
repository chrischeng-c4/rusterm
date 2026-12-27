//! Zero-subprocess macOS host hardware metrics (CPU, Apple GPU, Memory/Swap,
//! Disk space & R/W MB/s) and per-session agent process-tree accounting.
//!
//! Sampling runs on one background thread (`rusterm-sys-metrics`) every 2.0 s
//! (~200 µs total cost, < 0.01% CPU). `IOAccelerator` and `IOBlockStorageDriver`
//! `io_registry_entry_t` handles are cached once at startup and released on
//! `Drop` to avoid 1.1 ms IORegistry tree walks on every tick.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::live::SessionId;
use crate::processes::{self, MacProbe, ProcessRequest, TabProcesses, Tracker};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
/// While nobody sees the window: the samples are only for what it draws. Not
/// never, because a process is known as having left a tab only when it was
/// seen in its tree before.
const UNSEEN_INTERVAL: Duration = Duration::from_secs(10);
const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB_F64: f64 = 1024.0 * 1024.0;
const NO_SESSION: u64 = u64::MAX;

/// macOS memory pressure tier from `kern.memorystatus_vm_pressure_level`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryPressure {
    #[default]
    Normal,
    Warn,
    Critical,
}

impl MemoryPressure {
    pub fn label(self) -> &'static str {
        match self {
            MemoryPressure::Normal => "Normal",
            MemoryPressure::Warn => "Warn",
            MemoryPressure::Critical => "Critical",
        }
    }
}

/// Semantic alert severity for the Top Bar `sys-capsule` pill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlertLevel {
    #[default]
    Normal,
    Warning,
    Critical,
}

/// Process-tree resource accounting for one live `rusterm` session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionMetrics {
    pub session_id: SessionId,
    /// Human label (filled by UI from workspace/tab name if available).
    pub label: String,
    pub procs: usize,
    /// Multi-core CPU% summed over shell PID and all live descendants.
    pub cpu_pct: f32,
    /// Resident memory bytes summed over shell PID and all live descendants.
    pub rss_bytes: u64,
}

/// Full host + per-session resource snapshot sampled every 2.0 seconds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemMetrics {
    pub cpu_total_pct: f32,
    pub cpu_user_pct: f32,
    pub cpu_sys_pct: f32,
    pub gpu_util_pct: Option<f32>,
    pub gpu_wired_bytes: Option<u64>,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub mem_pressure: MemoryPressure,
    pub disk_avail_bytes: u64,
    pub disk_total_bytes: u64,
    pub disk_read_mb_s: f32,
    pub disk_write_mb_s: f32,
    pub sessions: Vec<SessionMetrics>,
}

impl SystemMetrics {
    pub fn mem_used_gb(&self) -> f64 {
        self.mem_used_bytes as f64 / GIB_F64
    }

    pub fn mem_total_gb(&self) -> f64 {
        self.mem_total_bytes as f64 / GIB_F64
    }

    pub fn mem_pct(&self) -> f32 {
        if self.mem_total_bytes == 0 {
            return 0.0;
        }
        (self.mem_used_bytes as f64 / self.mem_total_bytes as f64 * 100.0) as f32
    }

    pub fn swap_used_gb(&self) -> f64 {
        self.swap_used_bytes as f64 / GIB_F64
    }

    pub fn disk_avail_gb(&self) -> f64 {
        self.disk_avail_bytes as f64 / GIB_F64
    }

    pub fn gpu_wired_gb(&self) -> f64 {
        self.gpu_wired_bytes.unwrap_or(0) as f64 / GIB_F64
    }

    pub fn session(&self, id: SessionId) -> Option<&SessionMetrics> {
        self.sessions.iter().find(|s| s.session_id == id)
    }

    /// Semantic alert level for the Top Bar pill.
    pub fn alert_level(&self) -> AlertLevel {
        let disk_gb = self.disk_avail_gb();
        let mem_pct = self.mem_pct();
        if (self.disk_total_bytes > 0 && disk_gb < 20.0)
            || self.mem_pressure == MemoryPressure::Critical
            || mem_pct >= 94.0
        {
            return AlertLevel::Critical;
        }
        if (self.disk_total_bytes > 0 && disk_gb < 60.0)
            || self.cpu_total_pct >= 85.0
            || self.mem_pressure == MemoryPressure::Warn
            || mem_pct >= 85.0
        {
            return AlertLevel::Warning;
        }
        AlertLevel::Normal
    }

    /// Adaptive single-string text for Top Bar `sys-capsule`.
    /// Base: `CPU <n>% · Mem <used>G`
    /// Appends ` · GPU <n>%` iff `gpu_util_pct >= 20`, and ` · Disk <avail>G`
    /// iff `disk_avail_gb < 60.0`.
    pub fn format_top_capsule(&self) -> String {
        let mut out = format!(
            "CPU {:.0}% · Mem {:.1}G",
            self.cpu_total_pct.max(0.0),
            self.mem_used_gb().max(0.0)
        );
        if let Some(gpu) = self.gpu_util_pct {
            if gpu >= 20.0 {
                out.push_str(&format!(" · GPU {:.0}%", gpu));
            }
        }
        if self.disk_total_bytes > 0 && self.disk_avail_gb() < 60.0 {
            out.push_str(&format!(" · Disk {:.1}G", self.disk_avail_gb().max(0.0)));
        }
        out
    }
}

/// Formats the Context Row process-tree badge for a session, or `None` when
/// the session has no active tree usage worth displaying.
pub fn format_session_badge(session: &SessionMetrics) -> Option<String> {
    if session.procs == 0 && session.rss_bytes == 0 && session.cpu_pct < 1.0 {
        return None;
    }
    let procs_word = if session.procs == 1 { "proc" } else { "procs" };
    let rss_gb = session.rss_bytes as f64 / GIB_F64;
    let mem = if rss_gb >= 0.1 {
        format!("{rss_gb:.1}G")
    } else {
        format!("{:.0}M", session.rss_bytes as f64 / MIB_F64)
    };
    Some(format!(
        "{} {procs_word} · {:.0}% CPU · {mem}",
        session.procs,
        session.cpu_pct.max(0.0)
    ))
}

/// Raw per-PID observation used by [`aggregate_session_trees`].
#[derive(Clone, Copy, Debug)]
pub struct ProcSample {
    pub pid: u32,
    pub ppid: u32,
    pub rss_bytes: u64,
    /// Cumulative user + system CPU time in nanoseconds.
    pub cpu_time_ns: u64,
    /// Kernel start time in Unix microseconds. With `pid`, it identifies the process.
    pub started_us: u64,
}

/// The process tree of one tick: each pid, and its children.
pub(crate) struct ProcTree<'a> {
    by_pid: HashMap<u32, &'a ProcSample>,
    children: HashMap<u32, Vec<u32>>,
}

impl<'a> ProcTree<'a> {
    pub(crate) fn new(procs: &'a [ProcSample]) -> Self {
        let mut by_pid: HashMap<u32, &ProcSample> = HashMap::with_capacity(procs.len());
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in procs {
            by_pid.insert(p.pid, p);
            if p.ppid != p.pid {
                children.entry(p.ppid).or_default().push(p.pid);
            }
        }
        Self { by_pid, children }
    }

    /// The sample of `pid`, when it is in this tick.
    pub(crate) fn get(&self, pid: u32) -> Option<&'a ProcSample> {
        self.by_pid.get(&pid).copied()
    }

    /// `root` and every process below it, each once.
    pub(crate) fn descendants(&self, root: u32) -> Vec<u32> {
        let mut stack = vec![root];
        let mut visited = HashSet::new();
        let mut out = Vec::new();
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            out.push(pid);
            if let Some(kids) = self.children.get(&pid) {
                stack.extend(kids.iter().copied());
            }
        }
        out
    }
}

/// Pure function that walks `procs` parent->children edges rooted at each
/// `(session_id, root_pid)` pair, summing descendant count, RSS, and delta
/// CPU% over `elapsed_ns`.
pub fn aggregate_session_trees(
    roots: &[(SessionId, u32)],
    procs: &[ProcSample],
    prev_cpu_ns: &HashMap<u32, u64>,
    elapsed_ns: u64,
) -> Vec<SessionMetrics> {
    if roots.is_empty() || procs.is_empty() {
        return Vec::new();
    }
    let tree = ProcTree::new(procs);
    let mut out = Vec::with_capacity(roots.len());
    for &(session_id, root_pid) in roots {
        if tree.get(root_pid).is_none() {
            continue;
        }
        let mut count = 0usize;
        let mut rss_bytes = 0u64;
        let mut delta_cpu_ns = 0u64;
        for pid in tree.descendants(root_pid) {
            if let Some(sample) = tree.get(pid) {
                count += 1;
                rss_bytes = rss_bytes.saturating_add(sample.rss_bytes);
                if let Some(&prev) = prev_cpu_ns.get(&pid) {
                    delta_cpu_ns =
                        delta_cpu_ns.saturating_add(sample.cpu_time_ns.saturating_sub(prev));
                }
            }
        }
        let cpu_pct = if elapsed_ns > 0 {
            (delta_cpu_ns as f64 / elapsed_ns as f64 * 100.0) as f32
        } else {
            0.0
        };
        out.push(SessionMetrics {
            session_id,
            label: String::new(),
            procs: count,
            cpu_pct,
            rss_bytes,
        });
    }
    out.sort_by(|a, b| {
        b.cpu_pct
            .total_cmp(&a.cpu_pct)
            .then_with(|| b.rss_bytes.cmp(&a.rss_bytes))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    out
}

/// Returns true when the closed-panel Top Bar deadband says `next` should wake
/// the UI relative to `prev`.
pub fn should_wake_closed(
    prev: &SystemMetrics,
    next: &SystemMetrics,
    shown_session: Option<SessionId>,
) -> bool {
    if prev.alert_level() != next.alert_level() {
        return true;
    }
    if (prev.cpu_total_pct - next.cpu_total_pct).abs() >= 2.0 {
        return true;
    }
    if (prev.mem_used_gb() - next.mem_used_gb()).abs() >= 0.2 {
        return true;
    }
    let prev_gpu_shown = prev.gpu_util_pct.is_some_and(|g| g >= 20.0);
    let next_gpu_shown = next.gpu_util_pct.is_some_and(|g| g >= 20.0);
    if prev_gpu_shown != next_gpu_shown {
        return true;
    }
    if prev_gpu_shown {
        let dg = (prev.gpu_util_pct.unwrap_or(0.0) - next.gpu_util_pct.unwrap_or(0.0)).abs();
        if dg >= 2.0 {
            return true;
        }
    }
    let prev_disk_shown = prev.disk_total_bytes > 0 && prev.disk_avail_gb() < 60.0;
    let next_disk_shown = next.disk_total_bytes > 0 && next.disk_avail_gb() < 60.0;
    if prev_disk_shown != next_disk_shown {
        return true;
    }
    if prev_disk_shown && (prev.disk_avail_gb() - next.disk_avail_gb()).abs() >= 0.2 {
        return true;
    }
    if let Some(id) = shown_session {
        let prev_badge = prev.session(id).and_then(format_session_badge);
        let next_badge = next.session(id).and_then(format_session_badge);
        if prev_badge != next_badge {
            return true;
        }
    }
    false
}

// ============================================================================
// macOS Kernel / IOKit / libproc Native Sampling
// ============================================================================

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *mut c_void,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFRelease(cf: *const c_void);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

struct CfString(*const c_void);

impl CfString {
    fn new(s: &CStr) -> Option<Self> {
        // SAFETY: `s` is a valid NUL-terminated UTF-8 C string.
        let ptr = unsafe {
            CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        (!ptr.is_null()).then_some(Self(ptr))
    }
}

impl Drop for CfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by `CFStringCreateWithCString`.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn find_iokit_services(class_name: &CStr) -> Vec<u32> {
    let mut handles = Vec::new();
    // SAFETY: `IOServiceMatching` consumes a static C class name and transfers
    // ownership of the matching dictionary to `IOServiceGetMatchingServices`.
    unsafe {
        let matching = IOServiceMatching(class_name.as_ptr());
        if matching.is_null() {
            return handles;
        }
        let mut iter: u32 = 0;
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return handles;
        }
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            handles.push(entry);
        }
        IOObjectRelease(iter);
    }
    handles
}

fn cf_dict_i64(dict: *const c_void, key: &CfString) -> Option<i64> {
    // SAFETY: `dict` is verified to be a `CFDictionary` by caller and `key.0`
    // is a valid `CFString`.
    unsafe {
        let val = CFDictionaryGetValue(dict, key.0);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) != 0 {
            Some(out)
        } else {
            None
        }
    }
}

struct CachedIoKit {
    gpu_handles: Vec<u32>,
    disk_handles: Vec<u32>,
    k_perf_stats: Option<CfString>,
    k_gpu_util: Option<CfString>,
    k_gpu_wired: Option<CfString>,
    k_disk_stats: Option<CfString>,
    k_bytes_read: Option<CfString>,
    k_bytes_write: Option<CfString>,
}

impl CachedIoKit {
    fn open() -> Self {
        Self {
            gpu_handles: find_iokit_services(c"IOAccelerator"),
            disk_handles: find_iokit_services(c"IOBlockStorageDriver"),
            k_perf_stats: CfString::new(c"PerformanceStatistics"),
            k_gpu_util: CfString::new(c"Device Utilization %"),
            k_gpu_wired: CfString::new(c"In use system memory"),
            k_disk_stats: CfString::new(c"Statistics"),
            k_bytes_read: CfString::new(c"Bytes (Read)"),
            k_bytes_write: CfString::new(c"Bytes (Write)"),
        }
    }

    fn sample_gpu(&self) -> (Option<f32>, Option<u64>) {
        let (Some(k_perf), Some(k_util), Some(k_wired)) =
            (&self.k_perf_stats, &self.k_gpu_util, &self.k_gpu_wired)
        else {
            return (None, None);
        };
        let mut max_util: Option<f32> = None;
        let mut wired_sum: Option<u64> = None;
        for &entry in &self.gpu_handles {
            // SAFETY: `entry` is a live retained `io_registry_entry_t`.
            let prop =
                unsafe { IORegistryEntryCreateCFProperty(entry, k_perf.0, std::ptr::null(), 0) };
            if prop.is_null() {
                continue;
            }
            // SAFETY: Check type ID before reading as CFDictionary, then release.
            unsafe {
                if CFGetTypeID(prop) == CFDictionaryGetTypeID() {
                    if let Some(util) = cf_dict_i64(prop, k_util) {
                        let u = (util as f32).clamp(0.0, 100.0);
                        max_util = Some(max_util.map_or(u, |prev| prev.max(u)));
                    }
                    if let Some(wired) = cf_dict_i64(prop, k_wired) {
                        let w = wired.max(0) as u64;
                        wired_sum = Some(wired_sum.unwrap_or(0).saturating_add(w));
                    }
                }
                CFRelease(prop);
            }
        }
        (max_util, wired_sum)
    }

    fn sample_disk_bytes(&self) -> (u64, u64) {
        let (Some(k_stats), Some(k_read), Some(k_write)) =
            (&self.k_disk_stats, &self.k_bytes_read, &self.k_bytes_write)
        else {
            return (0, 0);
        };
        let mut read_total = 0u64;
        let mut write_total = 0u64;
        for &entry in &self.disk_handles {
            // SAFETY: `entry` is a live retained `io_registry_entry_t`.
            let prop =
                unsafe { IORegistryEntryCreateCFProperty(entry, k_stats.0, std::ptr::null(), 0) };
            if prop.is_null() {
                continue;
            }
            // SAFETY: Check type ID before reading as CFDictionary, then release.
            unsafe {
                if CFGetTypeID(prop) == CFDictionaryGetTypeID() {
                    if let Some(r) = cf_dict_i64(prop, k_read) {
                        read_total = read_total.saturating_add(r.max(0) as u64);
                    }
                    if let Some(w) = cf_dict_i64(prop, k_write) {
                        write_total = write_total.saturating_add(w.max(0) as u64);
                    }
                }
                CFRelease(prop);
            }
        }
        (read_total, write_total)
    }
}

impl Drop for CachedIoKit {
    fn drop(&mut self) {
        for &h in &self.gpu_handles {
            // SAFETY: `h` was returned by `IOIteratorNext`.
            unsafe { IOObjectRelease(h) };
        }
        for &h in &self.disk_handles {
            // SAFETY: `h` was returned by `IOIteratorNext`.
            unsafe { IOObjectRelease(h) };
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct XswUsage {
    xsu_total: u64,
    xsu_avail: u64,
    xsu_used: u64,
    xsu_pagesize: u32,
    xsu_encrypted: u8,
}

fn sysctl_val<T: Default>(name: &CStr) -> Option<T> {
    let mut val = T::default();
    let mut len = size_of::<T>();
    // SAFETY: `name` is NUL-terminated and `val` has `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(val)
}

#[derive(Clone, Copy, Default)]
struct CpuTicks {
    user: u32,
    system: u32,
    idle: u32,
    nice: u32,
}

#[allow(deprecated)]
fn read_cpu_ticks() -> Option<CpuTicks> {
    // SAFETY: Mach host_statistics call with exact HOST_CPU_LOAD_INFO_COUNT.
    unsafe {
        let mut info: libc::host_cpu_load_info_data_t = zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let rc = libc::host_statistics(
            libc::mach_host_self(),
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut info).cast(),
            &mut count,
        );
        if rc != libc::KERN_SUCCESS {
            return None;
        }
        Some(CpuTicks {
            user: info.cpu_ticks[libc::CPU_STATE_USER as usize],
            system: info.cpu_ticks[libc::CPU_STATE_SYSTEM as usize],
            idle: info.cpu_ticks[libc::CPU_STATE_IDLE as usize],
            nice: info.cpu_ticks[libc::CPU_STATE_NICE as usize],
        })
    }
}

#[allow(deprecated)]
fn read_memory() -> (u64, u64, u64, MemoryPressure) {
    let total = sysctl_val::<u64>(c"hw.memsize").unwrap_or(0);
    let swap = sysctl_val::<XswUsage>(c"vm.swapusage").map_or(0, |s| s.xsu_used);
    let pressure = match sysctl_val::<c_int>(c"kern.memorystatus_vm_pressure_level").unwrap_or(1) {
        4 => MemoryPressure::Critical,
        2 => MemoryPressure::Warn,
        _ => MemoryPressure::Normal,
    };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let used = unsafe {
        let mut info: libc::vm_statistics64_data_t = zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let rc = libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            (&raw mut info).cast(),
            &mut count,
        );
        if rc == libc::KERN_SUCCESS {
            let pages = u64::from(info.active_count)
                .saturating_add(u64::from(info.wire_count))
                .saturating_add(u64::from(info.compressor_page_count));
            pages.saturating_mul(page_size)
        } else {
            0
        }
    };
    (used, total, swap, pressure)
}

fn read_disk_space() -> (u64, u64) {
    // SAFETY: `statvfs` on static C path `"/"` with zeroed struct.
    unsafe {
        let mut stat: libc::statvfs = zeroed();
        if libc::statvfs(c"/".as_ptr(), &mut stat) == 0 {
            let frsize = stat.f_frsize as u64;
            let avail = (stat.f_bavail as u64).saturating_mul(frsize);
            let total = (stat.f_blocks as u64).saturating_mul(frsize);
            (avail, total)
        } else {
            (0, 0)
        }
    }
}

#[allow(deprecated)]
fn mach_timebase_ratio() -> (u64, u64) {
    // SAFETY: `mach_timebase_info` writes two u32 fields.
    unsafe {
        let mut info: libc::mach_timebase_info_data_t = zeroed();
        if libc::mach_timebase_info(&mut info) == 0 && info.denom > 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    }
}

/// How often this thread asked a process for its CPU time and memory.
#[cfg(test)]
pub(crate) mod counted {
    thread_local! {
        pub(crate) static TASKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
}

/// Every process of this user, from the one call that `claude_scan` makes too,
/// without numbers yet: see [`measure`].
fn list_proc_samples() -> Vec<ProcSample> {
    crate::claude_session::list_processes()
        .iter()
        .map(|one| ProcSample {
            pid: one.pid,
            ppid: one.ppid,
            rss_bytes: 0,
            cpu_time_ns: 0,
            started_us: one.started_us,
        })
        .collect()
}

/// Asks the processes in `wanted` for their CPU time and memory, and returns
/// those times. One that does not answer keeps 0.
fn measure(
    procs: &mut [ProcSample],
    wanted: &HashSet<u32>,
    (numer, denom): (u64, u64),
) -> HashMap<u32, u64> {
    let mut times = HashMap::with_capacity(wanted.len());
    for sample in procs.iter_mut().filter(|s| wanted.contains(&s.pid)) {
        let Ok(pid) = c_int::try_from(sample.pid) else {
            continue;
        };
        #[cfg(test)]
        counted::TASKS.set(counted::TASKS.get() + 1);
        // SAFETY: an all-zero `proc_taskinfo` is valid, and its size is passed.
        unsafe {
            let mut task: libc::proc_taskinfo = zeroed();
            let size = size_of::<libc::proc_taskinfo>() as c_int;
            let read =
                libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut task).cast(), size);
            if read == size {
                let ticks = task.pti_total_user.saturating_add(task.pti_total_system);
                sample.cpu_time_ns =
                    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64;
                sample.rss_bytes = task.pti_resident_size;
            }
        }
        times.insert(sample.pid, sample.cpu_time_ns);
    }
    times
}

pub(crate) struct SamplerState {
    iokit: CachedIoKit,
    tracker: Tracker,
    /// The rows of each tab at the last tick.
    tabs: Vec<TabProcesses>,
    timebase: (u64, u64),
    prev_cpu: Option<CpuTicks>,
    prev_disk_bytes: Option<(u64, u64)>,
    prev_proc_cpu: HashMap<u32, u64>,
    prev_at: Option<Instant>,
}

impl SamplerState {
    pub(crate) fn new() -> Self {
        Self {
            iokit: CachedIoKit::open(),
            timebase: mach_timebase_ratio(),
            prev_cpu: read_cpu_ticks(),
            prev_disk_bytes: None,
            prev_proc_cpu: HashMap::new(),
            prev_at: None,
            tracker: Tracker::new(),
            tabs: Vec::new(),
        }
    }

    /// A tick without numbers: only who belongs to which tab, so that one that
    /// leaves a tree is not missed.
    fn follow(&mut self, process: &ProcessRequest) {
        if !process.roots.is_empty() {
            self.tracker.follow(&list_proc_samples(), &process.roots);
        }
    }

    /// Whether the numbers are old enough for a window that nobody sees.
    fn is_due_unseen(&self) -> bool {
        self.prev_at
            .is_none_or(|at| at.elapsed() >= UNSEEN_INTERVAL)
    }

    /// The rows of each tab at the last tick.
    pub(crate) fn processes(&self) -> &[TabProcesses] {
        &self.tabs
    }

    pub(crate) fn sample(
        &mut self,
        roots: &[(SessionId, u32)],
        process: &ProcessRequest,
    ) -> SystemMetrics {
        let now = Instant::now();
        let elapsed = self.prev_at.map(|prev| now.saturating_duration_since(prev));
        let elapsed_secs = elapsed.map_or(0.0, |d| d.as_secs_f64());
        let elapsed_ns = elapsed.map_or(0, |d| d.as_nanos() as u64);

        let (cpu_total_pct, cpu_user_pct, cpu_sys_pct) = match (self.prev_cpu, read_cpu_ticks()) {
            (Some(prev), Some(curr)) => {
                self.prev_cpu = Some(curr);
                let du = curr.user.wrapping_sub(prev.user) as f64
                    + curr.nice.wrapping_sub(prev.nice) as f64;
                let ds = curr.system.wrapping_sub(prev.system) as f64;
                let di = curr.idle.wrapping_sub(prev.idle) as f64;
                let total = du + ds + di;
                if total > 0.0 {
                    (
                        ((du + ds) / total * 100.0) as f32,
                        (du / total * 100.0) as f32,
                        (ds / total * 100.0) as f32,
                    )
                } else {
                    (0.0, 0.0, 0.0)
                }
            }
            (_, curr) => {
                self.prev_cpu = curr;
                (0.0, 0.0, 0.0)
            }
        };

        let (mem_used_bytes, mem_total_bytes, swap_used_bytes, mem_pressure) = read_memory();
        let (gpu_util_pct, gpu_wired_bytes) = self.iokit.sample_gpu();
        let (disk_avail_bytes, disk_total_bytes) = read_disk_space();

        let disk_now = self.iokit.sample_disk_bytes();
        let (disk_read_mb_s, disk_write_mb_s) = match self.prev_disk_bytes {
            Some((prev_r, prev_w)) if elapsed_secs > 0.05 => (
                (disk_now.0.saturating_sub(prev_r) as f64 / MIB_F64 / elapsed_secs) as f32,
                (disk_now.1.saturating_sub(prev_w) as f64 / MIB_F64 / elapsed_secs) as f32,
            ),
            _ => (0.0, 0.0),
        };
        self.prev_disk_bytes = Some(disk_now);

        let sessions = if roots.is_empty() && process.roots.is_empty() {
            self.prev_proc_cpu.clear();
            self.tabs.clear();
            Vec::new()
        } else {
            let mut procs = list_proc_samples();
            // Only those of the tabs are asked for their numbers.
            let tree = ProcTree::new(&procs);
            let mut wanted = self.tracker.wanted(&tree, &process.roots);
            for &(_, root) in roots {
                wanted.extend(tree.descendants(root));
            }
            let times = measure(&mut procs, &wanted, self.timebase);
            self.tabs = self.tracker.update(
                processes::Input {
                    roots: &process.roots,
                    procs: &procs,
                    prev_cpu: &self.prev_proc_cpu,
                    elapsed_ns,
                    detail_tab: process.detail_tab.as_deref(),
                    marks: &process.marks,
                },
                &mut MacProbe,
            );
            let agg = aggregate_session_trees(roots, &procs, &self.prev_proc_cpu, elapsed_ns);
            self.prev_proc_cpu = times;
            agg
        };

        self.prev_at = Some(now);
        SystemMetrics {
            cpu_total_pct,
            cpu_user_pct,
            cpu_sys_pct,
            gpu_util_pct,
            gpu_wired_bytes,
            mem_used_bytes,
            mem_total_bytes,
            swap_used_bytes,
            mem_pressure,
            disk_avail_bytes,
            disk_total_bytes,
            disk_read_mb_s,
            disk_write_mb_s,
            sessions,
        }
    }
}

struct SamplerSignal {
    stop: bool,
    poke: u64,
}

/// Has the thread sample now.
fn poke((lock, cv): &(Mutex<SamplerSignal>, Condvar)) {
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    guard.poke = guard.poke.wrapping_add(1);
    cv.notify_all();
}

/// Background 2.0 s host + per-session resource sampler with deadband coalescing.
pub(crate) struct SysMetricsSampler {
    roots: Arc<Mutex<Vec<(SessionId, u32)>>>,
    panel_open: Arc<AtomicBool>,
    /// Whether anybody can see the window.
    seen: Arc<AtomicBool>,
    shown_session: Arc<AtomicU64>,
    signal: Arc<(Mutex<SamplerSignal>, Condvar)>,
    process_request: Arc<Mutex<ProcessRequest>>,
    latest_processes: Arc<Mutex<Vec<TabProcesses>>>,
    thread: Option<JoinHandle<()>>,
}

impl SysMetricsSampler {
    pub(crate) fn start(
        on_update: impl Fn(SystemMetrics) + Send + 'static,
    ) -> std::io::Result<Self> {
        let roots = Arc::new(Mutex::new(Vec::<(SessionId, u32)>::new()));
        let process_request = Arc::new(Mutex::new(ProcessRequest::default()));
        let latest_processes = Arc::new(Mutex::new(Vec::<TabProcesses>::new()));
        let panel_open = Arc::new(AtomicBool::new(false));
        let shown_session = Arc::new(AtomicU64::new(NO_SESSION));
        let seen = Arc::new(AtomicBool::new(true));
        let signal = Arc::new((
            Mutex::new(SamplerSignal {
                stop: false,
                poke: 0,
            }),
            Condvar::new(),
        ));

        let t_roots = Arc::clone(&roots);
        let t_open = Arc::clone(&panel_open);
        let t_shown = Arc::clone(&shown_session);
        let t_sig = Arc::clone(&signal);
        let t_seen = Arc::clone(&seen);
        let t_request = Arc::clone(&process_request);
        let t_latest = Arc::clone(&latest_processes);
        let thread = thread::Builder::new()
            .name("rusterm-sys-metrics".to_owned())
            .spawn(move || {
                let mut state = SamplerState::new();
                let mut last_sent: Option<SystemMetrics> = None;
                let mut last_poke = 0u64;
                // Whether this tick takes the numbers, or only follows the trees.
                let mut full = true;
                loop {
                    let snapshot_processes = t_request
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    if full {
                        let snapshot_roots = t_roots
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        let detail_on = snapshot_processes.detail_tab.is_some();
                        let next = state.sample(&snapshot_roots, &snapshot_processes);
                        *t_latest.lock().unwrap_or_else(PoisonError::into_inner) =
                            state.processes().to_vec();
                        let open = t_open.load(Ordering::SeqCst);
                        let shown = match t_shown.load(Ordering::SeqCst) {
                            NO_SESSION => None,
                            id => Some(id),
                        };
                        let should_send = match &last_sent {
                            None => true,
                            Some(_) if open || detail_on => true,
                            Some(prev) => should_wake_closed(prev, &next, shown),
                        };
                        if should_send {
                            last_sent = Some(next.clone());
                            on_update(next);
                        }
                    } else {
                        state.follow(&snapshot_processes);
                    }

                    let (lock, cv) = &*t_sig;
                    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.stop {
                        return;
                    }
                    if guard.poke != last_poke {
                        last_poke = guard.poke;
                        full = true;
                        continue;
                    }
                    let (next_guard, _) = cv
                        .wait_timeout(guard, SAMPLE_INTERVAL)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next_guard;
                    if guard.stop {
                        return;
                    }
                    let poked = guard.poke != last_poke;
                    last_poke = guard.poke;
                    full = poked || t_seen.load(Ordering::SeqCst) || state.is_due_unseen();
                }
            })?;

        Ok(Self {
            roots,
            panel_open,
            seen,
            shown_session,
            signal,
            process_request,
            latest_processes,
            thread: Some(thread),
        })
    }

    pub(crate) fn set_roots(&self, next: Vec<(SessionId, u32)>) {
        *self.roots.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }

    pub(crate) fn set_shown(&self, shown: Option<SessionId>) {
        self.shown_session
            .store(shown.unwrap_or(NO_SESSION), Ordering::SeqCst);
    }

    /// The tabs whose process trees are walked, with their shell pids.
    pub(crate) fn set_process_roots(&self, roots: Vec<processes::TabRoot>) {
        self.process_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .roots = roots;
    }

    /// Whether command text and ports are read. The Processes page sets it.
    pub(crate) fn set_process_detail(&self, tab: Option<String>) {
        let changed = {
            let mut request = self
                .process_request
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let changed = request.detail_tab != tab;
            request.detail_tab = tab;
            changed
        };
        if changed {
            // Wake the sampler now, as set_panel_open does, so the page fills at once.
            poke(&self.signal);
        }
    }

    /// The rows of each tab at the last tick.
    pub(crate) fn processes(&self) -> Vec<TabProcesses> {
        self.latest_processes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn is_panel_open(&self) -> bool {
        self.panel_open.load(Ordering::SeqCst)
    }

    /// Takes the numbers seldom while `seen` says that nobody sees the window.
    pub(crate) fn watch(&self, seen: &crate::seen::Seen) {
        let was = Arc::clone(&self.seen);
        let signal = Arc::clone(&self.signal);
        seen.tell(move |seen| {
            if !was.swap(seen, Ordering::SeqCst) && seen {
                // What is drawn now must not be what was true long ago.
                poke(&signal);
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn is_seen(&self) -> bool {
        self.seen.load(Ordering::SeqCst)
    }

    pub(crate) fn set_panel_open(&self, open: bool) {
        let prev = self.panel_open.swap(open, Ordering::SeqCst);
        if open && !prev {
            poke(&self.signal);
        }
    }
}

impl Drop for SysMetricsSampler {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.signal;
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            guard.stop = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
#[path = "sys_metrics_walk_tests.rs"]
mod walk_tests;

#[cfg(test)]
#[path = "sys_metrics_cost_tests.rs"]
mod cost_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn base_metrics() -> SystemMetrics {
        SystemMetrics {
            cpu_total_pct: 38.0,
            cpu_user_pct: 26.0,
            cpu_sys_pct: 12.0,
            gpu_util_pct: Some(14.0),
            gpu_wired_bytes: Some((1.2 * GIB as f64) as u64),
            mem_used_bytes: (46.2 * GIB as f64) as u64,
            mem_total_bytes: 64 * GIB,
            swap_used_bytes: (0.4 * GIB as f64) as u64,
            mem_pressure: MemoryPressure::Normal,
            disk_avail_bytes: (120.0 * GIB as f64) as u64,
            disk_total_bytes: 1000 * GIB,
            disk_read_mb_s: 12.0,
            disk_write_mb_s: 8.0,
            sessions: Vec::new(),
        }
    }

    #[test]
    fn process_tree_aggregates_descendants_and_ignores_unrelated_pids() {
        let roots = vec![(0, 100), (1, 200)];
        let procs = vec![
            // Session 0 tree: 100 -> 101 -> 102
            ProcSample {
                pid: 100,
                ppid: 1,
                rss_bytes: 100 * 1024 * 1024,
                cpu_time_ns: 1_000_000_000,
                started_us: 0,
            },
            ProcSample {
                pid: 101,
                ppid: 100,
                rss_bytes: 200 * 1024 * 1024,
                cpu_time_ns: 2_000_000_000,
                started_us: 0,
            },
            ProcSample {
                pid: 102,
                ppid: 101,
                rss_bytes: 300 * 1024 * 1024,
                cpu_time_ns: 3_000_000_000,
                started_us: 0,
            },
            // Session 1 tree: 200 only
            ProcSample {
                pid: 200,
                ppid: 1,
                rss_bytes: 50 * 1024 * 1024,
                cpu_time_ns: 500_000_000,
                started_us: 0,
            },
            // Unrelated PID
            ProcSample {
                pid: 999,
                ppid: 1,
                rss_bytes: 900 * 1024 * 1024,
                cpu_time_ns: 9_000_000_000,
                started_us: 0,
            },
        ];
        let mut prev = HashMap::new();
        prev.insert(100, 800_000_000); // +0.2s over 2s = 10%
        prev.insert(101, 1_000_000_000); // +1.0s over 2s = 50%
        prev.insert(102, 1_000_000_000); // +2.0s over 2s = 100%
        prev.insert(200, 400_000_000); // +0.1s over 2s = 5%

        let sessions = aggregate_session_trees(&roots, &procs, &prev, 2_000_000_000);
        assert_eq!(sessions.len(), 2);
        // Sorted by highest CPU% first: session 0 (160%), then session 1 (5%).
        assert_eq!(sessions[0].session_id, 0);
        assert_eq!(sessions[0].procs, 3);
        assert_eq!(sessions[0].rss_bytes, 600 * 1024 * 1024);
        assert!(
            (sessions[0].cpu_pct - 160.0).abs() < 0.5,
            "{:?}",
            sessions[0]
        );

        assert_eq!(sessions[1].session_id, 1);
        assert_eq!(sessions[1].procs, 1);
        assert_eq!(sessions[1].rss_bytes, 50 * 1024 * 1024);
        assert!((sessions[1].cpu_pct - 5.0).abs() < 0.5, "{:?}", sessions[1]);
    }

    #[test]
    fn deadband_suppresses_small_jitter_and_wakes_on_threshold_crossings() {
        let prev = base_metrics();
        // Sub-threshold jitter: |dCPU| < 2%, |dMem| < 0.2G, GPU < 20%, Disk >= 60G.
        let mut jitter = prev.clone();
        jitter.cpu_total_pct = 39.2;
        jitter.mem_used_bytes = (46.3 * GIB as f64) as u64;
        jitter.gpu_util_pct = Some(19.0);
        jitter.disk_avail_bytes = (118.0 * GIB as f64) as u64;
        assert!(
            !should_wake_closed(&prev, &jitter, None),
            "sub-threshold jitter must not wake UI"
        );

        // Crossing CPU >= 2% wakes immediately.
        let mut cpu_jump = prev.clone();
        cpu_jump.cpu_total_pct = 40.5;
        assert!(should_wake_closed(&prev, &cpu_jump, None));

        // Crossing GPU 20% visibility threshold wakes immediately.
        let mut gpu_on = prev.clone();
        gpu_on.gpu_util_pct = Some(22.0);
        assert!(should_wake_closed(&prev, &gpu_on, None));

        // Crossing Disk 60 GB warning threshold wakes immediately.
        let mut disk_warn = prev.clone();
        disk_warn.disk_avail_bytes = (55.0 * GIB as f64) as u64;
        assert!(should_wake_closed(&prev, &disk_warn, None));
    }

    #[test]
    fn adaptive_capsule_formats_conditional_gpu_and_disk_segments() {
        let mut m = base_metrics();
        assert_eq!(m.format_top_capsule(), "CPU 38% · Mem 46.2G");

        // GPU >= 20% appears.
        m.gpu_util_pct = Some(42.0);
        assert_eq!(m.format_top_capsule(), "CPU 38% · Mem 46.2G · GPU 42%");

        // Disk < 60 GB appears alongside GPU.
        m.disk_avail_bytes = (49.6 * GIB as f64) as u64;
        assert_eq!(
            m.format_top_capsule(),
            "CPU 38% · Mem 46.2G · GPU 42% · Disk 49.6G"
        );

        // GPU drops below 20%, Disk stays.
        m.gpu_util_pct = Some(14.0);
        assert_eq!(m.format_top_capsule(), "CPU 38% · Mem 46.2G · Disk 49.6G");
    }

    #[test]
    fn alert_level_matches_warning_and_critical_thresholds() {
        let m = base_metrics();
        assert_eq!(m.alert_level(), AlertLevel::Normal);

        let mut cpu_warn = base_metrics();
        cpu_warn.cpu_total_pct = 86.0;
        assert_eq!(cpu_warn.alert_level(), AlertLevel::Warning);

        let mut disk_warn = base_metrics();
        disk_warn.disk_avail_bytes = (49.6 * GIB as f64) as u64;
        assert_eq!(disk_warn.alert_level(), AlertLevel::Warning);

        let mut disk_crit = base_metrics();
        disk_crit.disk_avail_bytes = (18.0 * GIB as f64) as u64;
        assert_eq!(disk_crit.alert_level(), AlertLevel::Critical);

        let mut mem_crit = base_metrics();
        mem_crit.mem_pressure = MemoryPressure::Critical;
        assert_eq!(mem_crit.alert_level(), AlertLevel::Critical);
    }

    #[test]
    fn session_badge_formats_procs_cpu_and_rss() {
        let s = SessionMetrics {
            session_id: 0,
            label: "api".to_owned(),
            procs: 14,
            cpu_pct: 142.4,
            rss_bytes: (1.8 * GIB as f64) as u64,
        };
        assert_eq!(
            format_session_badge(&s).as_deref(),
            Some("14 procs · 142% CPU · 1.8G")
        );
    }

    #[test]
    fn live_native_sampler_collects_host_and_self_metrics_without_spawning() {
        let mut sampler = SamplerState::new();
        let snap = sampler.sample(&[(0, std::process::id())], &ProcessRequest::default());
        assert!(snap.mem_total_bytes > 0, "hw.memsize must be nonzero");
        assert!(snap.disk_total_bytes > 0, "statvfs('/') must be nonzero");
        assert!(
            snap.session(0).is_some_and(|s| s.procs >= 1),
            "process tree must include current PID: {:?}",
            snap.sessions
        );
    }
}
