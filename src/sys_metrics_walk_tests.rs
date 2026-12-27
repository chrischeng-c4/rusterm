//! What the sampler asks the processes of the Mac (#453): their numbers only
//! of those that belong to a tab.

use std::process::{Child, Command, Stdio};

use super::*;
use crate::home::Alone;

struct Ends(Child);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn shell(script: &str) -> Ends {
    let child = Command::new("/bin/sh")
        .alone()
        .args(["-c", script])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    Ends(child)
}

fn request(root: u32) -> ProcessRequest {
    ProcessRequest {
        roots: vec![processes::TabRoot {
            tab_id: "tab".to_owned(),
            pid: root,
        }],
        ..ProcessRequest::default()
    }
}

#[test]
fn only_the_processes_of_the_tabs_are_asked_for_their_numbers() {
    let tab = shell("sleep 30; true");
    thread::sleep(Duration::from_millis(500));
    let mut state = SamplerState::new();
    let before = counted::TASKS.get();
    let metrics = state.sample(&[(1, tab.0.id())], &request(tab.0.id()));
    let asked = counted::TASKS.get() - before;
    let session = metrics.session(1).expect("the tab has processes");
    assert!(session.procs >= 2 && session.rss_bytes > 0, "{session:?}");
    assert_eq!(asked, session.procs);
    assert_eq!(state.processes()[0].rows.len(), session.procs);
}

/// Its numbers are only for the window, so one that nobody sees is sampled
/// seldom, and at once when it can be seen again.
#[test]
fn a_window_that_nobody_sees_is_sampled_seldom() {
    let (told, samples) = std::sync::mpsc::channel();
    let sampler = SysMetricsSampler::start(move |_| {
        let _ = told.send(());
    })
    .unwrap();
    // Every sample is told while the panel is open.
    sampler.set_panel_open(true);
    let seen = crate::seen::Seen::default();
    sampler.watch(&seen);
    let wait = Duration::from_secs(5);
    samples.recv_timeout(wait).unwrap();
    seen.set(false);
    thread::sleep(Duration::from_millis(300));
    while samples.try_recv().is_ok() {}
    // The wait that had begun may still end, and then none for a long time.
    thread::sleep(SAMPLE_INTERVAL * 2 + Duration::from_millis(500));
    let unseen = samples.try_iter().count();
    assert!(unseen <= 1, "{unseen} samples while nobody sees the window");
    seen.set(true);
    let again = samples.recv_timeout(SAMPLE_INTERVAL / 2);
    assert!(again.is_ok(), "no sample when the window can be seen again");
}

/// Only a sample that sees it below the shell makes it part of the tab, so the
/// processes are looked at also while their numbers are not wanted.
#[test]
fn a_process_that_left_the_tree_of_a_covered_window_is_listed() {
    let sampler = SysMetricsSampler::start(|_| {}).unwrap();
    let seen = crate::seen::Seen::default();
    sampler.watch(&seen);
    seen.set(false);
    // The wait that had begun ends, and the long one begins.
    thread::sleep(SAMPLE_INTERVAL + Duration::from_millis(500));
    // The inner shell lives longer than two waits, and far less than one
    // sample of a covered window.
    let tab = shell("/bin/sh -c 'sleep 15 & sleep 4'; sleep 15");
    sampler.set_process_roots(request(tab.0.id()).roots);
    thread::sleep(Duration::from_secs(5));
    seen.set(true);
    let left = || {
        let tabs = sampler.processes();
        let rows = tabs.iter().flat_map(|tab| &tab.rows);
        rows.filter(|row| row.origin == processes::RowOrigin::Detached)
            .count()
    };
    let began = Instant::now();
    while left() == 0 && began.elapsed() < SAMPLE_INTERVAL / 2 {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(left(), 1, "{:?}", sampler.processes());
}

/// What left the tree still has its numbers.
#[test]
fn a_process_that_left_the_tree_is_still_asked() {
    // The inner shell ends, and its sleep goes to another parent.
    let tab = shell("/bin/sh -c 'sleep 8 & sleep 2'; sleep 30");
    thread::sleep(Duration::from_millis(500));
    let mut state = SamplerState::new();
    let request = request(tab.0.id());
    state.sample(&[], &request);
    thread::sleep(Duration::from_millis(2500));
    state.sample(&[], &request);
    let left: Vec<_> = state.processes()[0]
        .rows
        .iter()
        .filter(|row| row.origin == processes::RowOrigin::Detached)
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].rss_bytes > 0, "{left:?}");
}
