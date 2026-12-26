//! The order of a subscription and its "ok", and the subscribers that are gone
//! (#348).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use super::*;

const PATIENCE: Duration = Duration::from_secs(20);

fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Both ends of a connection. The one of the test has sent `subscribe`.
fn asked() -> (UnixStream, UnixStream) {
    let (rustermd, mut window) = UnixStream::pair().expect("a pair");
    window.set_read_timeout(Some(PATIENCE)).expect("a limit");
    let mut request = serde_json::to_vec(&DaemonRequest::Subscribe).expect("json");
    request.push(b'\n');
    window.write_all(&request).expect("sent");
    (rustermd, window)
}

/// Fills what `rustermd` can send before the window reads, so that its next
/// write waits. Returns how much that is.
fn fill(mut rustermd: &UnixStream) -> usize {
    rustermd.set_nonblocking(true).expect("non-blocking");
    let junk = [b'x'; 4096];
    let mut filled = 0;
    let mut size = junk.len();
    while size > 0 {
        match rustermd.write(&junk[..size]) {
            Ok(count) => filled += count,
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                size /= 2;
            }
        }
    }
    rustermd.set_nonblocking(false).expect("blocking");
    filled
}

fn line(window: &mut impl BufRead) -> String {
    let mut line = String::new();
    window.read_line(&mut line).expect("a line");
    line
}

fn json<T: serde::Serialize>(value: &T) -> String {
    format!("{}\n", serde_json::to_string(value).expect("json"))
}

/// The "ok" waits, and a tab changes meanwhile. The change is told, after the
/// "ok".
#[test]
fn a_change_while_the_ok_waits_is_told_after_it() {
    let state = Arc::new(DaemonState::new());
    let (rustermd, window) = asked();
    let filled = fill(&rustermd);
    let served = Arc::clone(&state);
    thread::spawn(move || handle_connection(rustermd, served));
    until("registered before the ok is out", || state.has_subscriber());
    state.wake_subscribers(7);

    let mut window = BufReader::new(window);
    let mut before = vec![0; filled];
    window.read_exact(&mut before).expect("what was there");
    assert_eq!(line(&mut window), json(&DaemonResponse::Ok));
    let wake = DaemonPush::Wake { session_id: 7 };
    assert_eq!(line(&mut window), json(&wake));
}

#[test]
fn a_subscriber_whose_ok_cannot_be_written_is_not_kept() {
    let state = Arc::new(DaemonState::new());
    let (rustermd, window) = asked();
    drop(window);
    handle_connection(rustermd, Arc::clone(&state));
    assert!(!state.has_subscriber());
}

/// Nothing is pushed here: the end of the connection is all there is to notice.
#[test]
fn a_subscriber_whose_window_has_gone_is_taken_out() {
    let state = Arc::new(DaemonState::new());
    let served: Vec<_> = (0..3)
        .map(|_| {
            let (rustermd, window) = asked();
            let state = Arc::clone(&state);
            let thread = thread::spawn(move || handle_connection(rustermd, state));
            let mut window = BufReader::new(window);
            assert_eq!(line(&mut window), json(&DaemonResponse::Ok));
            drop(window);
            thread
        })
        .collect();
    until("the threads end", || {
        served.iter().all(JoinHandle::is_finished)
    });
    assert!(!state.has_subscriber());
}
