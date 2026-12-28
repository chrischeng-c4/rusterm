use std::ffi::{c_void, CString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::slow_record::{
    came, control_part, count_ends, count_every, opening, part, pressed, turn, turn_ends, watch,
    Record, Times, COUNT_MOST_BYTES, LIMIT, MOST_BYTES,
};
use crate::turn_count::{of_event, Count};

const LATE: Duration = Duration::from_millis(150);

/// A new folder for one test. It goes with the test.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rt-slow-{}-{name}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self) -> PathBuf {
        self.0.join("slow.jsonl")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Asks nothing of macOS: the screen of the Mac may be locked.
fn record(folder: &Folder) -> Record {
    Record::with(folder.file(), || false, || false).unwrap()
}

fn read(file: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let lines = text.lines().map(serde_json::from_str);
    lines.collect::<Result<_, _>>().expect("whole lines")
}

fn until<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = get() {
            return found;
        }
        assert!(Instant::now() < end, "timeout: {what}");
        sleep(Duration::from_millis(5));
    }
}

fn first(file: &Path) -> Value {
    until("a line", || read(file).into_iter().next())
}

fn ms(value: &Value) -> u128 {
    value.as_u64().unwrap_or_else(|| panic!("{value}")).into()
}

#[test]
fn a_late_turn_names_what_took_the_time() {
    let folder = Folder::new("turn");
    watch(&record(&folder));
    turn(|| {
        let _command = part(control_part("tab.list"));
        sleep(Duration::from_millis(20));
        let _view = part("view");
        sleep(LATE);
    });
    let line = first(&folder.file());
    assert_eq!(line["stage"], "turn");
    let (all, view) = (ms(&line["ms"]), ms(&line["parts"]["view"]));
    let command = ms(&line["parts"]["control tab.list"]);
    assert!(view >= LATE.as_millis(), "{line}");
    // The outer one is without the part inside it, or both were more than all.
    assert!(command >= 20 && all >= view + command, "{line}");
    assert!(line["at"].as_str().unwrap().len() == 29, "{line}");
    let mode = std::fs::metadata(folder.file()).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
}

/// The turn in which the window gets its tabs begins before there is a record
/// (#435).
#[test]
fn the_turn_in_which_the_tabs_open_is_measured_from_its_start() {
    let folder = Folder::new("open");
    let open = opening();
    sleep(LATE);
    watch(&record(&folder));
    {
        let _view = part("view");
        sleep(Duration::from_millis(30));
    }
    drop(open);
    turn_ends();
    let line = first(&folder.file());
    assert_eq!(line["stage"], "turn");
    let (all, window) = (ms(&line["ms"]), ms(&line["parts"]["open window"]));
    let view = ms(&line["parts"]["view"]);
    assert!(window >= LATE.as_millis(), "{line}");
    // Without the part inside it, or both were more than all.
    assert!(view >= 30 && all >= window + view, "{line}");
}

/// A window that has no record, or a start that leads to no tabs.
#[test]
fn an_opening_without_a_record_leaves_nothing_behind() {
    let folder = Folder::new("open-none");
    let open = opening();
    sleep(LATE);
    drop(open);
    watch(&record(&folder));
    turn_ends();
    turn(|| {
        let _marker = part("save");
        sleep(LATE);
    });
    let line = first(&folder.file());
    assert!(line["parts"].get("save").is_some(), "{line}");
    assert!(line["parts"].get("open window").is_none(), "{line}");
}

#[test]
fn time_without_a_name_is_the_rest() {
    let folder = Folder::new("rest");
    watch(&record(&folder));
    turn(|| sleep(LATE));
    let line = first(&folder.file());
    assert!(ms(&line["rest"]) >= LATE.as_millis(), "{line}");
}

/// Whether the thread had much to do or did not get the processor.
#[test]
fn a_late_turn_has_the_time_that_its_thread_really_ran() {
    let folder = Folder::new("cpu");
    watch(&record(&folder));
    turn(|| sleep(LATE));
    let waits = first(&folder.file());
    assert!(ms(&waits["cpu"]) * 2 < ms(&waits["ms"]), "{waits}");
    turn(|| {
        let _busy = part("save");
        // SAFETY: the clock is one that macOS knows.
        let ran = || unsafe {
            let mut now: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now);
            Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
        };
        let start = ran();
        while ran() - start < LATE {}
    });
    let busy = until("the second line", || {
        read(&folder.file()).into_iter().nth(1)
    });
    assert!(ms(&busy["cpu"]) >= LATE.as_millis(), "{busy}");
    assert!(ms(&busy["cpu"]) <= ms(&busy["ms"]), "{busy}");
}

#[test]
fn a_turn_in_time_and_a_part_outside_a_turn_write_nothing() {
    let folder = Folder::new("quick");
    watch(&record(&folder));
    let late = part("view");
    sleep(LATE);
    drop(late);
    // A busy test machine can be late by itself, but not each time.
    let quick = (0..50).any(|_| {
        let start = Instant::now();
        turn(|| drop(part("view")));
        start.elapsed() < LIMIT
    });
    assert!(quick, "a very busy machine");
    turn(|| {
        let _marker = part("save");
        sleep(LATE);
    });
    let lines = until("the marker", || {
        let lines = read(&folder.file());
        let marked = lines.last()?["parts"].get("save").is_some();
        marked.then_some(lines)
    });
    for line in lines {
        assert!(ms(&line["ms"]) >= LIMIT.as_millis(), "{line}");
        assert!(line["parts"].get("save").is_some() || line["parts"].get("view").is_none());
    }
}

/// AppKit runs a loop inside a turn for a dialog.
#[test]
fn a_turn_inside_a_turn_counts_for_itself() {
    let folder = Folder::new("inside");
    watch(&record(&folder));
    let mut inside = Duration::ZERO;
    turn(|| {
        let _asks = part("view");
        sleep(Duration::from_millis(400));
        let start = Instant::now();
        turn(|| sleep(LATE));
        inside = start.elapsed();
    });
    let line = first(&folder.file());
    let all = ms(&line["ms"]);
    assert!(
        all >= LATE.as_millis() && all <= inside.as_millis(),
        "{line}"
    );
}

/// The lines about pictures, once `last` has one. It must have one.
fn pictures(folder: &Folder, last: u64) -> Vec<Value> {
    until("the last picture", || {
        let mut lines = read(&folder.file());
        lines.retain(|line| line["stage"] == "key to picture");
        lines
            .iter()
            .any(|line| line["tab"] == last)
            .then_some(lines)
    })
}

/// A key that `rustermd` has answered at once.
fn typed(times: &Times) {
    times.key();
    times.put(true);
    times.done(false);
}

fn another_screen(times: &Times) {
    times.screen(Instant::now(), true, false);
    times.built(times.screens());
}

/// A key whose picture is late, so that its line comes after all others.
fn a_late_picture(times: &Times) {
    typed(times);
    times.printed();
    sleep(LATE);
    another_screen(times);
}

#[test]
fn an_answer_that_is_heard_late_does_not_make_the_picture_late() {
    let folder = Folder::new("answer");
    let record = record(&folder);
    let [quick, slow, last] = [1, 2, 3].map(|tab| Times::new(tab, Some(record.clone())));
    for times in [&quick, &slow] {
        times.key();
        times.put(true);
        times.printed();
    }
    another_screen(&quick);
    // Its screen is read late, and the answer is heard later still.
    sleep(LATE);
    another_screen(&slow);
    sleep(LATE);
    for times in [&quick, &slow] {
        times.done(false);
        // The echo of the next key, which is not measured.
        times.put(true);
        times.done(false);
        times.printed();
        another_screen(times);
    }
    a_late_picture(&last);
    let lines = pictures(&folder, 3);
    let tabs: Vec<_> = lines.iter().map(|line| ms(&line["tab"])).collect();
    // A machine that is busy can make the first one late, but not that late.
    let first = lines.iter().find(|line| line["tab"] == 1);
    assert!(first.is_none_or(|line| ms(&line["ms"]) < 150), "{lines:?}");
    assert!(tabs.contains(&2), "{lines:?}");
    let line = lines.iter().find(|line| line["tab"] == 2).unwrap();
    assert!(ms(&line["reader"]) >= LATE.as_millis(), "{line}");
    assert!(ms(&line["rustermd"]) < ms(&line["reader"]), "{line}");
}

#[test]
fn a_screen_that_no_output_made_is_not_the_picture_of_a_key() {
    let folder = Folder::new("scroll");
    let record = record(&folder);
    let tab = |tab| Times::new(tab, Some(record.clone()));
    let (quiet, scrolled, slow, last) = (tab(1), tab(2), tab(3), tab(4));
    typed(&quiet);
    typed(&scrolled);
    typed(&slow);
    slow.printed();
    // A scroll soon after a key that prints nothing.
    sleep(LATE);
    scrolled.put(false);
    scrolled.done(true);
    another_screen(&scrolled);
    // A scroll or another size much later.
    sleep(Duration::from_millis(2100));
    another_screen(&quiet);
    // This program has printed in time. Only the reader takes so long.
    another_screen(&slow);
    a_late_picture(&last);
    let lines = pictures(&folder, 4);
    let tabs: Vec<_> = lines.iter().map(|line| ms(&line["tab"])).collect();
    assert_eq!(tabs, [3, 4], "{lines:?}");
    assert!(ms(&lines[0]["reader"]) >= 2100, "{lines:?}");
}

#[test]
fn a_key_that_the_tab_did_not_take_is_not_measured() {
    let folder = Folder::new("refused");
    let record = record(&folder);
    let [full, last] = [1, 2].map(|tab| Times::new(tab, Some(record.clone())));
    full.key();
    full.refused();
    sleep(LATE);
    // A report of the pointer, which is typed too.
    full.put(true);
    full.done(false);
    full.printed();
    another_screen(&full);
    a_late_picture(&last);
    let lines = pictures(&folder, 2);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(read(&folder.file()).len(), 1, "no line of another stage");
}

/// AppKit can still hand out an old event when a text comes in another way.
#[test]
fn a_key_press_of_long_ago_is_not_the_one_that_came_now() {
    let now = Instant::now() + Duration::from_secs(100);
    let second = Duration::from_secs(1);
    assert_eq!(pressed(now, second * 3), now - second * 3);
    assert_eq!(pressed(now, second * 60), now);
}

/// What comes much later is not the picture of the key.
#[test]
fn output_that_changes_nothing_is_not_the_picture_of_a_key() {
    let folder = Folder::new("nothing");
    let record = record(&folder);
    let key = |times: &Times| {
        times.key();
        times.put(true);
        times.done(false);
        times.printed();
    };
    let tabs = [
        Times::new(1, Some(record.clone())),
        Times::new(2, Some(record)),
    ];
    key(&tabs[0]);
    tabs[0].screen(Instant::now(), false, false);
    sleep(Duration::from_millis(2100));
    // The other tab has its picture late, but it has one.
    key(&tabs[1]);
    sleep(LATE);
    for times in &tabs {
        times.printed();
        times.screen(Instant::now(), true, false);
        times.built(times.screens());
    }
    assert_eq!(first(&folder.file())["tab"], 2);
    assert_eq!(read(&folder.file()).len(), 1);
}

static HIDDEN: AtomicBool = AtomicBool::new(false);

#[test]
fn a_hidden_window_writes_nothing() {
    let folder = Folder::new("hidden");
    let hidden = || HIDDEN.load(Ordering::SeqCst);
    watch(&Record::with(folder.file(), hidden, || false).unwrap());
    HIDDEN.store(true, Ordering::SeqCst);
    turn(|| sleep(LATE));
    // It was hidden when this one began.
    turn(|| {
        HIDDEN.store(false, Ordering::SeqCst);
        sleep(LATE);
    });
    turn(|| {
        let _marker = part("save");
        sleep(LATE);
    });
    let line = first(&folder.file());
    assert!(line["parts"].get("save").is_some(), "{line}");
}

static LOCKED: AtomicBool = AtomicBool::new(false);

/// macOS slows an app down while the screen is locked.
#[test]
fn a_locked_screen_writes_nothing() {
    let folder = Folder::new("locked");
    let locked = || LOCKED.load(Ordering::SeqCst);
    let record = Record::with(folder.file(), || false, locked).unwrap();
    watch(&record);
    LOCKED.store(true, Ordering::SeqCst);
    turn(|| sleep(LATE));
    until("the look at the lock", || {
        record.is_written_for_test().then_some(())
    });
    LOCKED.store(false, Ordering::SeqCst);
    sleep(AFTER_LOCK);
    turn(|| {
        let _marker = part("save");
        sleep(LATE);
    });
    let line = first(&folder.file());
    assert!(line["parts"].get("save").is_some(), "{line}");
}

/// Longer than the time after a lock in which nothing is written.
const AFTER_LOCK: Duration = Duration::from_millis(2100);

static LOCKED_AT_FIRST: AtomicBool = AtomicBool::new(true);
static ASKED: AtomicU64 = AtomicU64::new(0);

/// It is not locked any more when the line is made, and no line came before.
#[test]
fn a_moment_that_began_behind_a_locked_screen_is_not_written() {
    let folder = Folder::new("unlocked");
    let locked = || {
        let locked = LOCKED_AT_FIRST.load(Ordering::SeqCst);
        ASKED.fetch_add(1, Ordering::SeqCst);
        locked
    };
    watch(&Record::with(folder.file(), || false, locked).unwrap());
    turn(|| {
        let end = Instant::now() + Duration::from_secs(5);
        while ASKED.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            sleep(Duration::from_millis(5));
        }
        LOCKED_AT_FIRST.store(false, Ordering::SeqCst);
        sleep(LATE);
    });
    sleep(AFTER_LOCK);
    turn(|| {
        let _marker = part("save");
        sleep(LATE);
    });
    let line = first(&folder.file());
    assert!(line["parts"].get("save").is_some(), "{line}");
}

#[test]
fn a_file_has_a_largest_size_and_one_older_file_beside_it() {
    let folder = Folder::new("size");
    let old = folder.0.join("slow.1.jsonl");
    std::fs::write(&old, "from before\n").unwrap();
    std::fs::write(folder.file(), "x".repeat(MOST_BYTES as usize - 10) + "\n").unwrap();
    watch(&record(&folder));
    turn(|| sleep(LATE));
    let size = |file: &Path| std::fs::metadata(file).map_or(0, |meta| meta.len());
    until("a new file", || {
        (0 < size(&folder.file()) && size(&folder.file()) < 1000).then_some(())
    });
    assert_eq!(size(&old), MOST_BYTES - 9);
    assert_eq!(first(&folder.file())["stage"], "turn");
    assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 2);
}

/// Opening a pipe for writing waits until somebody reads it, as a disk that
/// does not answer.
#[test]
fn a_disk_that_does_not_answer_holds_nobody_and_the_lost_lines_are_counted() {
    let folder = Folder::new("disk");
    let path = CString::new(folder.file().as_os_str().as_bytes()).unwrap();
    // SAFETY: the path ends with a zero.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let record = record(&folder);
    watch(&record);
    let start = Instant::now();
    for _ in 0..200 {
        record.line_for_test();
    }
    let took = start.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");
    // Somebody reads now.
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(folder.file())
        .unwrap();
    let mut text = String::new();
    let mut part = [0; 4096];
    until("the first lines", || {
        let n = pipe.read(&mut part).unwrap_or(0);
        text.push_str(std::str::from_utf8(&part[..n]).unwrap());
        (text.lines().count() >= 60).then_some(())
    });
    record.line_for_test();
    // A writer that starts late takes the first line when some are lost already,
    // so more than one line can say it. None is lost without a word.
    let lost = until("each line, or a word of it", || {
        let n = pipe.read(&mut part).unwrap_or(0);
        text.push_str(std::str::from_utf8(&part[..n]).unwrap());
        let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
        let of = |line| serde_json::from_str::<Value>(line).unwrap()["lost"].as_u64();
        let lost: u64 = whole.lines().filter_map(of).sum();
        (whole.lines().count() as u64 + lost == 201).then_some(lost)
    });
    assert!((100..200).contains(&lost), "{lost}");
}

/// A program that sleeps, for a key that is looked at.
fn sleeper() -> crate::terminal::Terminal {
    use crate::home::Alone as _;
    let mut options = crate::terminal::SpawnOptions::new("/bin/sleep", "/").args(["30"]);
    options.alone();
    crate::terminal::Terminal::spawn(options, || {}).expect("a program")
}

#[test]
fn the_look_of_a_closed_tab_is_dropped() {
    let folder = Folder::new("closed");
    let record = record(&folder);
    let program = sleeper();
    let times = Times::new(1, Some(record.clone()));
    times.key_of(true, || Some(program.pid()));
    times.put(true);
    times.done(false);
    until("a look", || (record.looks_for_test() == 1).then_some(()));
    drop(times);
    record.line_for_test();
    until("no look", || (record.looks_for_test() == 0).then_some(()));
}

#[test]
fn a_key_that_finds_no_place_is_counted_as_lost() {
    static HELD: AtomicBool = AtomicBool::new(true);
    let held = || {
        while HELD.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(5));
        }
        false
    };
    let folder = Folder::new("full");
    let record = Record::with(folder.file(), || false, held).unwrap();
    // The writer waits with the first one, and the rest fill its queue.
    for _ in 0..71 {
        record.line_for_test();
        sleep(Duration::from_millis(1));
    }
    let times = Times::new(1, Some(record.clone()));
    times.key_of(true, || Some(1));
    HELD.store(false, Ordering::SeqCst);
    until("the writer", || record.is_written_for_test().then_some(()));
    record.line_for_test();
    // 72 lines and one key.
    until("each line, or a word of it", || {
        let lines = read(&folder.file());
        let lost: u64 = lines.iter().filter_map(|line| line["lost"].as_u64()).sum();
        (lines.len() as u64 + lost == 73).then_some(())
    });
}

#[test]
fn a_method_from_outside_is_named_only_when_it_is_known() {
    assert_eq!(control_part("tab.list"), "control tab.list");
    assert_eq!(control_part("msg.send"), "control msg.send");
    for odd in ["", "tab.list ", "/Users/someone/secret", "tab.nothing"] {
        assert_eq!(control_part(odd), "control other", "{odd}");
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopGetCurrent() -> *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFRunLoopTimerCreate(
        allocator: *const c_void,
        at: f64,
        every: f64,
        flags: usize,
        order: isize,
        call: extern "C" fn(*const c_void, *mut c_void),
        context: *const c_void,
    ) -> *const c_void;
    fn CFRunLoopAddTimer(run_loop: *const c_void, timer: *const c_void, mode: *const c_void);
    fn CFRelease(what: *const c_void);
}

extern "C" fn slow(_: *const c_void, _: *mut c_void) {
    let _part = part("telemetry");
    sleep(LATE);
}

/// The real run loop of macOS, on the thread of the test. It waits before and
/// after the timer, and that is no time of a turn.
#[test]
fn a_turn_of_the_run_loop_is_measured_without_its_waits() {
    let folder = Folder::new("loop");
    let file = folder.file();
    thread::spawn(move || {
        watch(&Record::with(file, || false, || false).unwrap());
        // SAFETY: the calls follow the rules of CoreFoundation, all on the
        // thread of this run loop, and the timer is released once.
        unsafe {
            let at = CFAbsoluteTimeGetCurrent() + 1.;
            let none = std::ptr::null();
            // It comes again, so that the loop has something to wait for.
            let timer = CFRunLoopTimerCreate(none, at, 60., 0, 0, slow, none);
            CFRunLoopAddTimer(CFRunLoopGetCurrent(), timer, kCFRunLoopDefaultMode);
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 2.5, 0);
            CFRelease(timer);
        }
        count_ends();
    })
    .join()
    .unwrap();
    // The observers of the run loop count its turns too.
    let count = first(&folder.0.join("turns.jsonl"));
    assert!(count["turns"]["none"][0].as_u64() >= Some(1), "{count}");
    let line = first(&folder.file());
    assert!(ms(&line["parts"]["telemetry"]) >= LATE.as_millis());
    assert!(ms(&line["rest"]) < 1000, "with a wait: {line}");
    assert_eq!(read(&folder.file()).len(), 1);
}

fn counts(folder: &Folder) -> PathBuf {
    folder.0.join("turns.jsonl")
}

/// The thread runs on a processor for so long.
fn busy(how_long: Duration) {
    // SAFETY: the clock is one that macOS knows.
    let ran = || unsafe {
        let mut now: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now);
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    };
    let start = ran();
    while ran() - start < how_long {}
}

/// What made the thread work, as `redraws` and the parts say it (#467).
#[test]
fn a_count_says_what_made_the_thread_work() {
    let folder = Folder::new("count");
    watch(&record(&folder));
    for _ in 0..3 {
        turn(|| {
            crate::redraws::arrived("shown tab");
            let _view = part("view");
            busy(Duration::from_millis(2));
        });
    }
    turn(|| {
        crate::redraws::arrived("hidden tab");
        crate::redraws::arrived("hidden tab");
    });
    turn(|| {
        crate::redraws::arrived("system metrics");
        crate::redraws::arrived("hidden tab");
    });
    turn(|| drop(part("key")));
    turn(|| {});
    count_ends();
    let line = first(&counts(&folder));
    let turns = &line["turns"];
    assert_eq!(turns["shown tab"][0], 3, "{line}");
    assert_eq!(turns["shown tab"][1], 3, "{line}");
    assert!(turns["shown tab"][2].as_f64().unwrap() >= 6., "{line}");
    assert_eq!(turns["hidden tab"][0], 1, "{line}");
    assert_eq!(turns["hidden tab"][1], 0, "{line}");
    assert_eq!(turns["hidden tab + system metrics"][0], 1, "{line}");
    assert_eq!(turns["key"][0], 1, "{line}");
    assert_eq!(turns["none"][0], 1, "{line}");
    assert_eq!(line["values"]["hidden tab"], 3, "{line}");
    assert_eq!(line["values"]["shown tab"], 3, "{line}");
    assert!(line["thread"].as_f64().unwrap() >= 6., "{line}");
    assert!(line["s"].is_u64(), "{line}");
}

#[test]
fn a_count_is_written_when_its_time_is_over_and_starts_anew() {
    let folder = Folder::new("period");
    watch(&record(&folder));
    turn(|| crate::redraws::arrived("answer"));
    assert!(!counts(&folder).exists(), "its time is not over");
    count_every(Duration::ZERO);
    turn(|| crate::redraws::arrived("hive"));
    turn(|| crate::redraws::arrived("telemetry"));
    let lines = until("two counts", || {
        let lines = read(&counts(&folder));
        (lines.len() >= 2).then_some(lines)
    });
    assert_eq!(lines[0]["values"]["answer"], 1, "{}", lines[0]);
    assert_eq!(lines[0]["values"]["hive"], 1, "{}", lines[0]);
    assert!(lines[1]["values"].get("answer").is_none(), "{}", lines[1]);
    assert_eq!(lines[1]["turns"]["telemetry"][0], 1, "{}", lines[1]);
}

static UNSEEN: AtomicBool = AtomicBool::new(false);

#[test]
fn a_count_has_the_turns_that_nobody_saw() {
    let folder = Folder::new("unseen");
    let hidden = || UNSEEN.load(Ordering::SeqCst);
    watch(&Record::with(folder.file(), hidden, || false).unwrap());
    turn(|| {});
    UNSEEN.store(true, Ordering::SeqCst);
    turn(|| {});
    turn(|| {});
    count_ends();
    let line = first(&counts(&folder));
    assert_eq!(line["unseen"], 2, "{line}");
    assert_eq!(line["turns"]["none"][0], 3, "{line}");
}

/// A name that is not on the list of the code does not get into the file.
#[test]
fn a_count_has_only_names_from_its_list() {
    let folder = Folder::new("names");
    watch(&record(&folder));
    turn(|| crate::redraws::arrived("made up"));
    count_ends();
    let line = first(&counts(&folder));
    assert_eq!(line["values"]["other"], 1, "{line}");
    assert!(!line.to_string().contains("made up"), "{line}");
}

/// A part names its cause also when the turn has another one, and each is
/// counted in `values` once.
#[test]
fn a_count_has_the_causes_that_only_a_part_names() {
    let folder = Folder::new("parts");
    watch(&record(&folder));
    turn(|| drop(part("start of a tab")));
    turn(|| {
        crate::redraws::arrived("answer");
        drop(part("start of a tab"));
        drop(part("open window"));
    });
    turn(|| {
        came("key");
        drop(part("key"));
    });
    count_ends();
    let line = first(&counts(&folder));
    assert_eq!(line["turns"]["start of a tab"][0], 1, "{line}");
    let all = "answer + start of a tab + open window";
    assert_eq!(line["turns"][all][0], 1, "{line}");
    assert_eq!(line["values"]["start of a tab"], 2, "{line}");
    assert_eq!(line["values"]["open window"], 1, "{line}");
    assert_eq!(line["values"]["key"], 1, "{line}");
}

/// What came between two turns is not a cause of the second one.
#[test]
fn a_turn_begins_without_causes() {
    let folder = Folder::new("reset");
    watch(&record(&folder));
    came("hive");
    turn(|| {});
    count_ends();
    let line = first(&counts(&folder));
    assert_eq!(line["turns"]["none"][0], 1, "{line}");
    assert_eq!(line["values"]["hive"], 1, "{line}");
}

#[test]
fn a_line_of_the_count_covers_five_minutes() {
    let count = Count::new(Duration::ZERO);
    let now = Instant::now();
    assert!(!count.is_due(now + Duration::from_secs(299)));
    assert!(count.is_due(now + Duration::from_secs(300)));
}

#[test]
fn the_count_has_a_largest_size_of_its_own_and_one_older_file() {
    let folder = Folder::new("count-size");
    let file = counts(&folder);
    let old = folder.0.join("turns.1.jsonl");
    // Larger than the record of slow moments may be, and kept.
    std::fs::write(&file, "x".repeat(2 * MOST_BYTES as usize) + "\n").unwrap();
    watch(&record(&folder));
    turn(|| {});
    count_ends();
    until("the line", || {
        (std::fs::read_to_string(&file).ok()?.lines().count() == 2).then_some(())
    });
    assert!(!old.exists());
    std::fs::write(&file, "x".repeat(COUNT_MOST_BYTES as usize - 10) + "\n").unwrap();
    turn(|| {});
    count_ends();
    until("a new file", || {
        (old.exists() && !read(&file).is_empty()).then_some(())
    });
}

/// Three days of use must fit.
#[test]
fn the_two_files_of_the_count_hold_days() {
    assert_eq!(COUNT_MOST_BYTES, 1024 * 1024);
}

#[test]
fn an_event_of_the_window_has_its_cause() {
    use objc2_app_kit::NSEventType as Type;
    // The key code of V.
    const V: u16 = 9;
    let of = |kind, command, code| of_event(kind, command, code);
    for kind in [
        Type::MouseMoved,
        Type::LeftMouseDragged,
        Type::MouseEntered,
        Type::MouseExited,
    ] {
        assert_eq!(of(kind, false, 0), "pointer move");
    }
    for kind in [Type::LeftMouseDown, Type::LeftMouseUp, Type::RightMouseDown] {
        assert_eq!(of(kind, false, 0), "click");
    }
    for kind in [Type::ScrollWheel, Type::Magnify] {
        assert_eq!(of(kind, false, 0), "wheel");
    }
    assert_eq!(of(Type::KeyDown, false, V), "key");
    assert_eq!(of(Type::KeyDown, true, 0), "shortcut");
    assert_eq!(of(Type::KeyDown, true, V), "paste");
    assert_eq!(of(Type::KeyUp, false, 0), "key up");
    assert_eq!(of(Type::FlagsChanged, false, 0), "modifier key");
    assert_eq!(of(Type::AppKitDefined, false, 0), "system event");
}

fn source(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(file);
    std::fs::read_to_string(path).unwrap()
}

/// A release build keeps no counts of `redraws`, and must count all the same.
#[test]
fn a_release_build_hears_what_arrived() {
    let text = source("redraws.rs");
    let from = text.find("fn arrived(").unwrap();
    let body = &text[from..];
    let heard = body
        .find("crate::slow_record::came(source);")
        .expect("came");
    assert!(heard < body.find("if cfg!(debug_assertions)").unwrap());
}

/// Each thing that reaches the window has a cause.
#[test]
fn each_receiver_of_the_window_names_its_cause() {
    for file in ["lib.rs", "context_view.rs", "start_claude_view.rs"] {
        let text = source(file);
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            // The inbox hears its tabs, and each names itself. The page of a
            // `rustermd` that is silent is no window with tabs.
            let apart = ["cx.receive(inbox", "// no cause:"];
            let before = lines[at.saturating_sub(1)];
            if !line.contains("cx.receive(")
                || apart.iter().any(|a| line.contains(a) || before.contains(a))
            {
                continue;
            }
            let next = lines[at..lines.len().min(at + 5)].join("\n");
            let named = ["came(", "arrived(", "part("];
            assert!(
                named.iter().any(|name| next.contains(name)),
                "{file}:{}: {line}",
                at + 1
            );
        }
    }
}

/// The monitor of the events is put up with the observers of the turns.
#[test]
fn the_window_hears_its_events() {
    let text = source("slow_record.rs");
    let from = text.find("fn observe_this_thread()").unwrap();
    assert!(text[from..].contains("watch_events();"));
}

/// The first line covers the opening of the window also in `thread`.
#[test]
fn the_first_count_begins_with_the_opening() {
    let folder = Folder::new("first");
    let open = opening();
    busy(LATE);
    watch(&record(&folder));
    drop(open);
    turn_ends();
    count_ends();
    let line = first(&counts(&folder));
    assert!(line["thread"].as_f64().unwrap() >= 150., "{line}");
}
