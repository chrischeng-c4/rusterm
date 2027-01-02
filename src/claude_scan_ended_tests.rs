//! A tab whose shell has ended, and what the scanner says of it (#331). The
//! process table is made up, so no process id has to be used a second time.

use super::tests::{info, listed, scanner_for, scratch, slot, value};
use super::*;
use crate::daemon::{DaemonServer, DaemonState, SpawnSessionRequest};
use crate::home::Alone;
use crate::terminal::{ExitStatus, SpawnOptions};
use crate::{Program, Rusterm, Session, Status, Workspace};
use std::fs;

const ENDED: Option<ExitStatus> = Some(ExitStatus::Code(0));

fn sh(script: &str) -> SpawnSessionRequest {
    let mut options = SpawnOptions::new("/bin/sh", "/").args(["-c", script]);
    options.alone();
    SpawnSessionRequest::from_options("w".to_owned(), options, false)
}

/// Shell 1 had the process id 100 and has ended. In the table of
/// [`scanner_for`] another process has that id now, with 101 under it.
fn ended() -> Shells {
    listed(&[(1, 100, ENDED)])
}

#[test]
fn an_ended_tab_gets_no_conversation_of_what_has_its_process_id_now() {
    // A Claude under a new shell with the id, and one that has the id itself.
    for (label, file) in [("under", "101.json"), ("itself", "100.json")] {
        let dir = scratch(&format!("ended-{label}"));
        fs::write(dir.join(file), br#"{"sessionId":"other","name":"n"}"#).unwrap();
        let scanner = scanner_for(&dir, ended());
        // One with no conversation, and one that still shows its own.
        for before in [None, Some(info("own", Some("mine")))] {
            let a = slot(before.clone());
            scanner.register(1, Arc::clone(&a));
            scanner.scan();
            let now = value(&a);
            assert!(now.is_none() || now == before, "{label}: {now:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn the_tab_with_the_genuine_claude_has_it_alone() {
    let dir = scratch("ended-genuine");
    fs::write(dir.join("101.json"), br#"{"sessionId":"sess-b"}"#).unwrap();
    // The shell of the new tab 2 got the id of the ended one.
    let scanner = scanner_for(&dir, listed(&[(1, 100, ENDED), (2, 100, None)]));
    let (a, b) = (slot(Some(info("sess-a", None))), slot(None));
    scanner.register(1, Arc::clone(&a));
    scanner.register(2, Arc::clone(&b));
    assert_eq!(scanner.scan(), vec![1, 2]);
    assert_eq!(value(&a), None);
    assert_eq!(value(&b), Some(info("sess-b", None)));
    assert_eq!(scanner.walks(), 1);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn timed_passes_with_an_ended_tab_read_no_process_table() {
    // The id is free, used by a shell with a Claude, or named by a file.
    for (label, pid, file) in [
        ("free", 900, None),
        ("used", 100, Some("101.json")),
        ("left", 900, Some("900.json")),
        ("broken", 900, Some("900.json")),
    ] {
        let dir = scratch(&format!("ended-timed-{label}"));
        fs::write(dir.join("301.json"), br#"{"sessionId":"sess-c"}"#).unwrap();
        let body = if label == "broken" {
            "{"
        } else {
            r#"{"sessionId":"left"}"#
        };
        if let Some(file) = file {
            fs::write(dir.join(file), body).unwrap();
        }
        let scanner = scanner_for(&dir, listed(&[(1, pid, ENDED), (3, 300, None)]));
        let (a, c) = (slot(None), slot(None));
        scanner.register(1, Arc::clone(&a));
        scanner.register(3, Arc::clone(&c));
        scanner.periodic();
        assert_eq!(value(&c), Some(info("sess-c", None)), "{label}");
        for _ in 0..5 {
            assert!(scanner.periodic().is_empty(), "{label}");
        }
        assert_eq!(scanner.walks(), 1, "{label}");
        assert_eq!(value(&a), None, "{label}");
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn an_ended_tab_alone_needs_no_process_table() {
    let dir = scratch("ended-alone");
    fs::write(dir.join("101.json"), br#"{"sessionId":"other"}"#).unwrap();
    let scanner = scanner_for(&dir, ended());
    let a = slot(Some(info("own", None)));
    scanner.register(1, Arc::clone(&a));
    assert_eq!(scanner.scan(), vec![1]);
    assert_eq!(value(&a), None);
    assert_eq!(scanner.walks(), 0);
    fs::remove_dir_all(&dir).unwrap();
}

/// As before: the next pass after the end takes the conversation away, and the
/// window is told of it once.
#[test]
fn an_ended_tab_whose_process_id_is_free_is_cleared_once() {
    let dir = scratch("ended-free");
    fs::write(dir.join("301.json"), br#"{"sessionId":"sess-c"}"#).unwrap();
    let scanner = scanner_for(&dir, listed(&[(1, 900, ENDED)]));
    let a = slot(Some(info("own", Some("mine"))));
    scanner.register(1, Arc::clone(&a));
    assert_eq!(scanner.scan(), vec![1]);
    assert_eq!(value(&a), None);
    assert!(!scanner.unknown(1));
    fs::write(dir.join("301.json"), br#"{"sessionId":"sess-later"}"#).unwrap();
    assert!(scanner.scan().is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

/// As before: a killed Claude that ran in place of the shell leaves its file,
/// and the tab keeps what it has until that file is gone.
#[test]
fn an_ended_tab_keeps_its_conversation_while_the_file_of_its_claude_is_there() {
    let dir = scratch("ended-left");
    let file = dir.join("900.json");
    for body in [r#"{"sessionId":"own","name":"mine"}"#, "{"] {
        fs::write(&file, body).unwrap();
        let scanner = scanner_for(&dir, listed(&[(1, 900, ENDED)]));
        let own = info("own", Some("mine"));
        let a = slot(Some(own.clone()));
        scanner.register(1, Arc::clone(&a));
        assert!(scanner.scan().is_empty(), "{body}");
        assert_eq!(value(&a), Some(own), "{body}");
        fs::remove_file(&file).unwrap();
        assert_eq!(scanner.scan(), vec![1], "{body}");
        assert_eq!(value(&a), None, "{body}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// As before: an old file with the id counts too, also when a process that did
/// not write it has the id. Here that is the process of the test.
#[test]
fn an_ended_tab_keeps_its_conversation_while_an_earlier_file_has_its_process_id() {
    let dir = scratch("ended-earlier");
    let pid = std::process::id();
    let file = dir.join(format!("{pid}.json"));
    let body = r#"{"sessionId":"own","procStart":"Mon Jan  1 00:00:00 2001"}"#;
    fs::write(&file, body).unwrap();
    let folder = Folder::load(&dir);
    let alive = std::iter::once(pid).collect();
    assert!(folder.living(&alive).unwrap().is_empty(), "it is of nobody");
    let scanner = scanner_for(&dir, listed(&[(1, pid, ENDED)]));
    let own = info("own", Some("mine"));
    let a = slot(Some(own.clone()));
    scanner.register(1, Arc::clone(&a));
    assert!(scanner.scan().is_empty());
    assert_eq!(value(&a), Some(own));
    fs::remove_file(&file).unwrap();
    assert_eq!(scanner.scan(), vec![1]);
    assert_eq!(value(&a), None);
    fs::remove_dir_all(&dir).unwrap();
}

/// A window that starts again finds the tab ended. Nothing is said of it, so
/// the window keeps the id that it saved.
#[test]
fn a_file_with_the_old_process_id_does_not_take_the_saved_id_away() {
    let dir = scratch("ended-saved");
    fs::write(dir.join("100.json"), br#"{"sessionId":"any"}"#).unwrap();
    let scanner = scanner_for(&dir, ended());
    let a = slot(None);
    scanner.register(1, Arc::clone(&a));
    assert!(scanner.scan().is_empty());
    assert_eq!(value(&a), None);
    assert!(scanner.unknown(1));
    fs::remove_dir_all(&dir).unwrap();
}

/// A job of the background service is of no tab, whatever id it has.
#[test]
fn a_background_job_with_the_old_process_id_keeps_nothing() {
    let dir = scratch("ended-job");
    fs::write(
        dir.join("100.json"),
        br#"{"sessionId":"job","kind":"bg","jobId":"aaaa"}"#,
    )
    .unwrap();
    let scanner = scanner_for(&dir, ended());
    let a = slot(Some(info("own", None)));
    scanner.register(1, Arc::clone(&a));
    assert_eq!(scanner.scan(), vec![1]);
    assert_eq!(value(&a), None);
    fs::remove_dir_all(&dir).unwrap();
}

/// As before: nothing is known, and it is tried again.
#[test]
fn an_ended_tab_keeps_its_conversation_while_the_folder_cannot_be_listed() {
    let dir = scratch("ended-unlisted");
    // A file in place of the folder.
    let sessions = dir.join("sessions");
    fs::write(&sessions, "").unwrap();
    let scanner = scanner_for(&sessions, listed(&[(1, 900, ENDED)]));
    let own = info("own", None);
    let a = slot(Some(own.clone()));
    scanner.register(1, Arc::clone(&a));
    assert!(scanner.scan().is_empty());
    assert_eq!(value(&a), Some(own));
    fs::remove_file(&sessions).unwrap();
    fs::create_dir(&sessions).unwrap();
    assert_eq!(scanner.periodic(), vec![1]);
    assert_eq!(value(&a), None);
    fs::remove_dir_all(&dir).unwrap();
}

/// The value and the word to the window belong together: a tab that was changed
/// and not told would show its old conversation on and on.
#[test]
fn a_pass_without_a_process_table_changes_no_tab_and_the_next_one_tells() {
    let dir = scratch("ended-no-table");
    let empty = scratch("ended-no-table-empty");
    fs::write(dir.join("301.json"), br#"{"sessionId":"sess-c"}"#).unwrap();
    let read = Arc::new(AtomicBool::new(false));
    let table: Table = {
        let read = Arc::clone(&read);
        Arc::new(move || {
            if read.load(Ordering::SeqCst) {
                vec![(300, 1), (301, 300)]
            } else {
                Vec::new()
            }
        })
    };
    let shells = listed(&[(1, 900, ENDED), (2, 901, ENDED), (3, 300, None)]);
    let scanner = Scanner::new(shells, table);
    scanner.set_dir(dir.clone());
    scanner.set_names(Arc::new(|pid| {
        claude_session::process_name(pid).or_else(|| (pid == 300).then(|| b"zsh".to_vec()))
    }));
    let own = info("own", None);
    let (a, b, c) = (slot(Some(own.clone())), slot(Some(own.clone())), slot(None));
    scanner.register(1, Arc::clone(&a));
    // A folder that needs no table.
    scanner.register_in(2, Arc::clone(&b), Some(empty.clone()));
    scanner.register(3, Arc::clone(&c));
    assert!(scanner.scan().is_empty());
    assert_eq!((value(&a), value(&b)), (Some(own.clone()), Some(own)));
    assert!(scanner.unknown(1) && scanner.unknown(2));

    read.store(true, Ordering::SeqCst);
    let mut told = scanner.periodic();
    told.sort_unstable();
    assert_eq!(told, vec![1, 2, 3]);
    assert_eq!((value(&a), value(&b)), (None, None));
    fs::remove_dir_all(&dir).unwrap();
    fs::remove_dir_all(&empty).unwrap();
}

/// The end of a real shell reaches the scanner through `rustermd`.
#[test]
fn a_shell_that_ended_in_rustermd_gets_no_conversation() {
    let dir = scratch("ended-real");
    let sessions = dir.join("sessions");
    fs::create_dir(&sessions).unwrap();
    let sock = dir.join("d.sock");
    let server = DaemonServer::start_with_state(&sock, Arc::new(DaemonState::new())).unwrap();
    let client = Arc::new(DaemonClient::connect(&sock).unwrap());
    let shell = client.spawn_session(sh("read line")).unwrap();
    let pid = shell.pid.unwrap();
    let asked = Arc::clone(&client);
    let shells: Shells = Arc::new(move || asked.status().ok().map(|s| shells_of(&s)));
    // What has the id of the shell now runs a Claude.
    let table: Table = Arc::new(move || vec![(pid, 1), (300_101, pid)]);
    let scanner = Scanner::new(shells, table);
    scanner.set_dir(sessions.clone());
    fs::write(sessions.join("300101.json"), br#"{"sessionId":"other"}"#).unwrap();
    let a = slot(None);
    scanner.register(shell.id, Arc::clone(&a));
    scanner.scan();
    assert_eq!(value(&a), Some(info("other", None)), "while it runs");

    client.write_user(shell.id, b"\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.program_status(shell.id).unwrap().exit.is_none() {
        assert!(Instant::now() < deadline, "the shell did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
    let listed = client.status().unwrap();
    assert_eq!(listed.sessions[0].pid, Some(pid), "it keeps the id");
    // A change, so that the pass is made.
    fs::write(sessions.join("300101.json"), br#"{"sessionId":"later"}"#).unwrap();
    assert_eq!(scanner.scan(), vec![shell.id]);
    assert_eq!(value(&a), None);
    client.shutdown().unwrap();
    server.join();
    fs::remove_dir_all(&dir).unwrap();
}

/// As before: the window shows the last conversation of an ended tab until the
/// pass after the end, and an id that waits for its resume stays.
#[test]
fn the_window_shows_the_last_conversation_until_the_pass_after_the_end() {
    let mut tab = Session::new("/p", None, Program::Claude, Status::Idle);
    tab.live = Some(1);
    tab.claude_session_id = Some("own".to_owned());
    tab.session_name = Some("mine".to_owned());
    tab.waiting_claude_session_id = Some("waits".to_owned());
    let mut shown = Rusterm::new(vec![Workspace::new("w", vec![tab])]);
    let mut after = |seen: Option<ClaudeSessionInfo>| {
        shown.session_changed(1, ENDED, None, seen.as_ref(), false);
        let tab = &shown.workspaces[0].sessions[0];
        assert_eq!(tab.exit, ENDED);
        assert_eq!(tab.waiting_claude_session_id.as_deref(), Some("waits"));
        (tab.claude_session_id.clone(), tab.session_name.clone())
    };
    let own = (Some("own".to_owned()), Some("mine".to_owned()));
    assert_eq!(after(Some(info("own", Some("mine")))), own);
    assert_eq!(after(None), (None, None));
}
