//! The process table with the start of each process (#453): the sampler takes
//! it in place of one question for each process.

use std::collections::HashMap;
use std::mem::{size_of, zeroed};

use super::*;

fn asked(pid: u32) -> Option<(u32, u64)> {
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and its size is passed.
    unsafe {
        let mut bsd: libc::proc_bsdinfo = zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as c_int;
        let pid = c_int::try_from(pid).ok()?;
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bsd).cast(), size);
        (read == size).then(|| {
            let started = bsd.pbi_start_tvsec * 1_000_000 + bsd.pbi_start_tvusec;
            (bsd.pbi_ppid, started)
        })
    }
}

#[test]
fn the_table_says_parent_and_start_as_the_single_question_does() {
    let listed = list_processes();
    let by_pid: HashMap<u32, Listed> = listed.iter().map(|one| (one.pid, *one)).collect();
    let me = std::process::id();
    let mine = by_pid[&me];
    assert_eq!(Some((mine.ppid, mine.started_us)), asked(me));
    let mut same = 0;
    for one in &listed {
        // Some end between the two looks.
        let Some((ppid, started)) = asked(one.pid) else {
            continue;
        };
        if started == one.started_us && ppid == one.ppid {
            same += 1;
        }
    }
    // A process that is made or given to another parent meanwhile differs.
    assert!(same * 10 >= listed.len() * 9, "{same} of {}", listed.len());
}
