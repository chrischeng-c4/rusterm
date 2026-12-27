//! How the answer with a screen gets through the socket (#353): in how many
//! pieces, and what a reader that stops holds up. The tests count bytes and
//! reads and not the time, so a busy machine changes nothing.

use std::io::Read;
use std::os::fd::AsRawFd;

use super::*;
use crate::daemon::DaemonState;

/// The send buffer that macOS gives a Unix socket by itself.
const SMALL: usize = 8 * 1024;

/// The question for a screen without the name of a form: today's form.
fn before_runs(id: SessionId) -> DaemonRequest {
    DaemonRequest::Snapshot {
        id,
        forms: Vec::new(),
    }
}

/// A `rustermd` in this process, with its files in a folder of its own.
struct Real {
    folder: PathBuf,
    socket: PathBuf,
    state: Arc<DaemonState>,
    server: Option<DaemonServer>,
    client: DaemonClient,
}

impl Real {
    fn start(tag: &str) -> Self {
        let folder = PathBuf::from(format!("/tmp/hg-socket-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let socket = folder.join("d.sock");
        let state = Arc::new(DaemonState::new());
        let server = DaemonServer::start_with_state(&socket, Arc::clone(&state)).unwrap();
        let client = DaemonClient::connect(&socket).unwrap();
        Self {
            folder,
            socket,
            state,
            server: Some(server),
            client,
        }
    }

    /// A tab whose program has printed this screen and now reads its input. The
    /// terminal shows what is typed there.
    fn tab(&self, screen: &Snapshot) -> SessionId {
        let printed = self.folder.join("screen");
        fs::write(&printed, print_of(screen)).unwrap();
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", "cat \"$1\"; exec cat > /dev/null", "sh"])
            .args([&printed])
            .env("PATH", "/usr/bin:/bin")
            .size(screen.size.columns, screen.size.rows);
        options.alone();
        let request = SpawnSessionRequest::from_options("socket".into(), options, false);
        let id = self.client.spawn_session(request).unwrap().id;
        wait_for("the screen", || {
            self.client.snapshot(id).unwrap().title.as_deref() == Some("printed")
        });
        id
    }

    /// The answer to the question for this screen, with the end of the line.
    fn answer(&self, id: SessionId) -> String {
        screen_line(self.client.snapshot(id).unwrap()) + "\n"
    }

    /// A connection that has asked for a screen and has read nothing.
    fn asked(&self, id: SessionId) -> RpcConn {
        let mut conn = RpcConn::connect(&self.socket).unwrap();
        ask(&mut conn, &before_runs(id));
        conn
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown();
            server.join();
        }
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn wait_for(what: &str, mut there: impl FnMut() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !there() {
        assert!(Instant::now() < end, "{what} did not come");
        thread::sleep(Duration::from_millis(5));
    }
}

fn ask(conn: &mut RpcConn, question: &DaemonRequest) {
    let mut question = serde_json::to_vec(question).unwrap();
    question.push(b'\n');
    conn.writer.write_all(&question).unwrap();
}

/// How many bytes wait in the socket for this end to read them.
fn waiting(stream: &UnixStream) -> usize {
    let mut count: libc::c_int = 0;
    // SAFETY: the descriptor is open, and there is room for the one number.
    let result = unsafe { libc::ioctl(stream.as_raw_fd(), libc::FIONREAD, &mut count) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    count as usize
}

/// How many bytes `rustermd` has put into the socket when it can go no further
/// without a reader: `all` of them, or fewer that stay the same for a while.
fn put(stream: &UnixStream, all: usize) -> usize {
    let end = Instant::now() + PATIENCE;
    let (mut last, mut since) = (0, Instant::now());
    loop {
        let count = waiting(stream);
        if count != last {
            (last, since) = (count, Instant::now());
        }
        let stuck = count > 0 && since.elapsed() > Duration::from_secs(3);
        if count >= all || stuck || Instant::now() > end {
            return count;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Reads a line as the window does, and counts the reads.
fn read_in_pieces(reader: &mut BufReader<UnixStream>) -> (usize, Vec<u8>) {
    let (mut reads, mut line) = (0, Vec::new());
    while line.last() != Some(&b'\n') {
        let piece = reader.fill_buf().unwrap();
        assert!(!piece.is_empty(), "the connection ended");
        line.extend_from_slice(piece);
        let count = piece.len();
        reader.consume(count);
        reads += 1;
    }
    (reads, line)
}

#[test]
fn a_screen_is_sent_whole_before_anything_of_it_is_read() {
    let real = Real::start("whole");
    for (name, screen) in [
        ("plain", plain(200, 60)),
        ("full", colourful(200, 60)),
        ("small", plain(80, 24)),
    ] {
        let id = real.tab(&screen);
        let answer = real.answer(id);
        let mut conn = real.asked(id);
        assert_eq!(
            put(conn.reader.get_ref(), answer.len()),
            answer.len(),
            "{name}: rustermd waits for the reader"
        );
        assert!(read_in_pieces(&mut conn.reader).1 == answer.as_bytes());

        // A connection that is used again sends the next one whole too.
        ask(&mut conn, &before_runs(id));
        let again = put(conn.reader.get_ref(), answer.len());
        assert_eq!(again, answer.len(), "{name}, second answer");
    }
}

#[test]
fn the_window_takes_a_screen_that_is_there_in_a_few_reads() {
    let real = Real::start("reads");
    let id = real.tab(&colourful(200, 60));
    let answer = real.answer(id);
    let mut conn = real.asked(id);
    put(conn.reader.get_ref(), answer.len());
    let (reads, line) = read_in_pieces(&mut conn.reader);
    assert!(line == answer.as_bytes());
    assert!(
        reads <= 8,
        "{reads} reads for {} bytes, {} each",
        line.len(),
        line.len() / reads
    );
}

/// The other way round: a `rustermd` whose socket has the 8 KB of macOS.
#[test]
fn a_screen_of_an_older_rustermd_arrives_in_its_small_pieces() {
    let socket = PathBuf::from(format!("/tmp/hg-socket-old-{}.sock", std::process::id()));
    let _ = fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let screen = colourful(200, 60);
    let answer = screen_line(screen.clone()) + "\n";
    let old = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(PATIENCE)).unwrap();
        let mut question = String::new();
        BufReader::new(&stream).read_line(&mut question).unwrap();
        (&stream).write_all(answer.as_bytes()).unwrap();
        question
    });
    let mut conn = RpcConn::connect(&socket).unwrap();
    let DaemonResponse::Snapshot { snapshot } = conn.call(&ASK).unwrap() else {
        panic!("not a screen");
    };
    assert!(snapshot == screen);
    assert_eq!(
        old.join().unwrap().trim(),
        serde_json::to_string(&ASK).unwrap()
    );
    let _ = fs::remove_file(&socket);
}

/// More than the buffer holds, read by a window that takes 8 KB at a time and
/// begins late.
#[test]
fn a_very_large_screen_arrives_complete_also_at_an_older_window() {
    let real = Real::start("large");
    let id = real.tab(&colourful(420, 110));
    let answer = real.answer(id);
    assert!(answer.len() > 3_000_000, "{} bytes", answer.len());

    let conn = real.asked(id);
    let there = put(conn.reader.get_ref(), answer.len());
    assert!(there < answer.len(), "this test needs a larger screen");
    let mut old = BufReader::with_capacity(SMALL, conn.writer);
    assert!(read_in_pieces(&mut old).1 == answer.as_bytes());

    assert_eq!(
        screen_line(real.client.snapshot(id).unwrap()) + "\n",
        answer
    );
}

/// As many as one window can have: two readers and the queues of the tabs.
#[test]
fn readers_that_stop_or_leave_hold_neither_rustermd_nor_other_tabs() {
    // Four files for each connection, beside the other tests.
    crate::open_files::raise().unwrap();
    let real = Real::start("stopped");
    let id = real.tab(&plain(200, 60));
    let other = real.tab(&plain(80, 24));
    let answer = real.answer(id);

    let stopped: Vec<RpcConn> = (0..PATIENT + 2).map(|_| real.asked(id)).collect();
    for conn in &stopped {
        // rustermd is done with each of them.
        assert_eq!(put(conn.reader.get_ref(), answer.len()), answer.len());
    }
    // It answers for the same tab and for another one, and takes their input.
    assert_eq!(real.answer(id), answer);
    real.client.write_user(other, b"typed").unwrap();
    wait_for("what was typed", || {
        real.client
            .tail_lines(other, 24)
            .unwrap()
            .concat()
            .contains("typed")
    });

    // Some leave in the middle of the answer, some before it is made.
    for (index, mut conn) in stopped.into_iter().enumerate() {
        if index % 2 == 0 {
            conn.reader.read_exact(&mut [0; 100]).unwrap();
        }
        drop(conn);
        drop(real.asked(id));
    }
    assert_eq!(real.answer(id), answer);
}

/// The messages of a subscription are small. A window that does not read them
/// for 2 s is dropped, and that must be noticed after a few of them.
#[test]
fn a_subscriber_that_does_not_read_is_still_dropped() {
    let real = Real::start("subscriber");
    let mut conn = RpcConn::connect(&real.socket).unwrap();
    ask(&mut conn, &DaemonRequest::Subscribe);
    let mut ok = String::new();
    conn.reader.read_line(&mut ok).unwrap();
    assert_eq!(ok.trim(), line_of(&DaemonResponse::Ok));

    // It is on the list of rustermd a moment after the "ok".
    wait_for("the subscriber", || real.state.has_subscriber());
    let news = "n".repeat(5 * SMALL);
    real.state.notify_auto_nudge_fired(7, news, 1);
    // Nothing is read until rustermd hangs up. macOS then refuses a new limit.
    wait_for("the end", || conn.set_limit(PATIENCE).is_err());
    let mut rest = Vec::new();
    conn.reader.read_to_end(&mut rest).unwrap();
    assert!(
        rest.len() <= 2 * SMALL,
        "{} bytes waited for a subscriber that does not read",
        rest.len()
    );
}

/// Where the time of a reader of the window goes, for each screen: the question
/// for the state, the wait for the first byte of the screen (`rustermd` makes it
/// and begins to write it), the way through the socket, reading the answer, and
/// comparing it with the last screen. "Changed" types a letter before each
/// question, so that `rustermd` has to make the screen anew. Today's form and
/// runs (#335) take turns; the load is printed beside the numbers.
///
/// cargo test --release --lib measure_the_way -- --ignored --nocapture
#[test]
#[ignore = "a measurement"]
fn measure_the_way_of_a_screen() {
    const ROUNDS: usize = 300;
    let real = Real::start("measure");
    for (name, made_up) in [
        ("200x60", plain(200, 60)),
        ("200x60, colours and Chinese", colourful(200, 60)),
    ] {
        let id = real.tab(&made_up);
        let mut conn = RpcConn::connect(&real.socket).unwrap();
        let mut typed = 0;
        for changed in [false, true] {
            let load_before = load();
            let mut last = real.client.snapshot(id).unwrap();
            let mut times: [[Times; 6]; 2] = Default::default();
            let mut sizes = [0; 2];
            for round in 0..ROUNDS {
                // Neither of the two always goes first.
                for form in [round % 2, 1 - round % 2] {
                    if changed {
                        // A new line before the terminal takes no more letters.
                        typed += 1;
                        let key: &[u8] = if typed % 100 == 0 { b"\r" } else { b"x" };
                        real.client.write_user(id, key).unwrap();
                    }
                    // The letter is shown, and both threads sleep, as between
                    // two keys.
                    thread::sleep(Duration::from_millis(5));
                    let question = match form {
                        0 => before_runs(id),
                        _ => DaemonRequest::screen_of(id),
                    };

                    let start = Instant::now();
                    conn.call(&DaemonRequest::ProgramStatus { id }).unwrap();
                    let state = Instant::now();
                    ask(&mut conn, &question);
                    conn.reader.fill_buf().unwrap();
                    let first = Instant::now();
                    let (_, line) = read_in_pieces(&mut conn.reader);
                    let through = Instant::now();
                    let screen = straight(std::str::from_utf8(&line).unwrap().trim());
                    let read = Instant::now();
                    black_box(screen == last);
                    let compared = Instant::now();

                    sizes[form] = line.len();
                    last = screen;
                    for (times, (from, to)) in times[form].iter_mut().zip([
                        (start, state),
                        (state, first),
                        (first, through),
                        (through, read),
                        (read, compared),
                        (start, compared),
                    ]) {
                        times.0.push(to - from);
                    }
                }
            }
            println!(
                "{name}, {}: load {load_before:.0} to {:.0}",
                if changed { "changed" } else { "the same" },
                load()
            );
            let names = ["state", "first byte", "socket", "read", "compare", "all"];
            for ((form, times), size) in ["today", "runs"].iter().zip(&times).zip(sizes) {
                println!("  {form}, {size} bytes");
                for (name, times) in names.iter().zip(times) {
                    println!(
                        "    {name:>10}: {:7.2} ms, 90 %: {:7.2}, 99 %: {:7.2}",
                        times.at(50),
                        times.at(90),
                        times.at(99)
                    );
                }
            }
        }
        real.client.close_session(id).unwrap();
    }
}
