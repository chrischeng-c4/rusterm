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
