//! How the answer with a screen is read (#314): what it asks of the allocator,
//! and that each answer means the same as when it is read as [`DaemonResponse`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as Counter;
use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::mpsc::{self, Sender};

use super::*;
use crate::daemon::{DaemonServer, DaemonTabLayout, DaemonWorkspaceLayout};
use crate::home::Alone;
use crate::terminal::{Cursor, CursorShape, LinkRun, MouseMode, SpawnOptions};

/// The allocator of the system, with a count for each thread. It serves all
/// unit tests, so it does nothing else.
struct Counting;

thread_local! {
    static ALLOCATIONS: Counter<u64> = const { Counter::new(0) };
}

fn count() {
    // A thread that ends has no counter any more.
    let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
}

// SAFETY: each call goes on to the allocator of the system, unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        System.realloc(pointer, layout, size)
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// How often `work` allocates on this thread. Growing counts too.
fn allocations<T>(work: impl FnOnce() -> T) -> (u64, T) {
    let before = ALLOCATIONS.with(Counter::get);
    let value = work();
    (ALLOCATIONS.with(Counter::get) - before, value)
}

/// How long a test waits for the other end before it fails. Long, for a busy
/// machine; nothing here comes near it.
const PATIENCE: Duration = Duration::from_secs(30);

/// The question without the name of a form, as a window before #335 asks it.
const ASK: DaemonRequest = DaemonRequest::Snapshot {
    id: 7,
    forms: Vec::new(),
};

fn screen(columns: u16, rows: u16, cell: impl Fn(usize) -> Cell) -> Snapshot {
    let count = usize::from(columns) * usize::from(rows);
    Snapshot {
        size: Size { columns, rows },
        cells: (0..count).map(cell).collect(),
        cursor: Some(Cursor {
            column: 2,
            row: 1,
            shape: CursorShape::Bar,
            blinking: true,
        }),
        cursor_cell: Some((2, 1)),
        title: Some("a made-up title".into()),
        bells: 1,
        history: 120,
        bracketed_paste: true,
        ..empty_snapshot()
    }
}

/// Plain text in the colours of the theme.
fn plain(columns: u16, rows: u16) -> Snapshot {
    screen(columns, rows, |index| Cell {
        character: char::from(b'a' + (index % 26) as u8),
        extra: None,
        foreground: Color::Default,
        background: Color::Default,
        flags: CellFlags::NONE,
    })
}

/// Chinese in wide cells with a new colour in each one, and now and then a mark
/// that belongs to the character.
fn colourful(columns: u16, rows: u16) -> Snapshot {
    screen(columns, rows, |index| {
        let shade = (index / 2 % 251) as u8;
        let wide = index % 2 == 0;
        Cell {
            character: if wide {
                ['終', '端', '畫', '面'][index / 2 % 4]
            } else {
                '\0'
            },
            extra: (index % 100 == 0).then(|| "\u{fe0f}".into()),
            foreground: Color::Rgb(shade, 255 - shade, 128),
            background: Color::Indexed(shade),
            flags: if wide {
                CellFlags::WIDE | CellFlags::BOLD
            } else {
                CellFlags::NONE
            },
        }
    })
}

/// A small screen with something in every field.
fn full() -> Snapshot {
    let mut screen = colourful(4, 2);
    screen.links = vec![LinkRun {
        row: 0,
        start: 0,
        end: 3,
        uri: "https://example.com/?a=\"b\"\\c".into(),
    }];
    screen.above = plain(4, 1).cells;
    screen.above_cut = true;
    screen.below = plain(4, 1).cells;
    screen.exit = Some(ExitStatus::Code(1));
    screen.mouse_mode = MouseMode::Drag;
    screen
}

fn line_of(response: &DaemonResponse) -> String {
    serde_json::to_string(response).unwrap()
}

fn screen_line(snapshot: Snapshot) -> String {
    line_of(&DaemonResponse::Snapshot { snapshot })
}

/// A connection to a `rustermd` that answers each request with the bytes sent
/// on the channel, as they are. It hangs up after the last one, when the channel
/// is gone. Neither end waits longer than [`PATIENCE`] for the other.
fn answering() -> (RpcConn, Sender<Vec<u8>>) {
    let (here, there) = UnixStream::pair().unwrap();
    for end in [&here, &there] {
        end.set_read_timeout(Some(PATIENCE)).unwrap();
        end.set_write_timeout(Some(PATIENCE)).unwrap();
    }
    let (answers, next) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut requests = BufReader::new(there.try_clone().unwrap()).lines();
        let mut there = there;
        // No question is waited for when there is no answer left.
        while let Ok(answer) = next.recv() {
            if !matches!(requests.next(), Some(Ok(_))) || there.write_all(&answer).is_err() {
                return;
            }
        }
    });
    let writer = here.try_clone().unwrap();
    let reader = BufReader::new(here);
    let conn = RpcConn {
        reader,
        writer,
        pid: None,
    };
    (conn, answers)
}

/// Asks as the queue of a tab does, and gives up at the time limit.
fn ask_patiently(conn: &mut RpcConn) -> io::Result<DaemonResponse> {
    conn.call_patiently(&ASK, &mut |_| true)
}

fn told(answer: io::Result<DaemonResponse>) -> Result<String, String> {
    match answer {
        Ok(response) => Ok(format!("{response:?}")),
        Err(error) => Err(format!("{:?}: {error}", error.kind())),
    }
}

/// The line read as [`DaemonResponse`] and nothing else, with the check of the
/// size that every answer gets.
fn as_the_enum(line: &str) -> Result<String, String> {
    let read = serde_json::from_str::<DaemonResponse>(line).and_then(DaemonResponse::checked);
    told(read.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)))
}

/// Both ways to ask for a screen understand each line as [`DaemonResponse`]
/// alone does, with the same errors at the same places.
fn same_as_the_enum<'a>(lines: impl IntoIterator<Item = &'a str>) {
    let (mut conn, answers) = answering();
    for line in lines {
        let sent = format!("{line}\n");
        answers.send(sent.clone().into_bytes()).unwrap();
        answers.send(sent.clone().into_bytes()).unwrap();
        // One reads the line without the blanks around it, the other as it is.
        assert_eq!(told(conn.call(&ASK)), as_the_enum(sent.trim()), "{line}");
        assert_eq!(told(ask_patiently(&mut conn)), as_the_enum(&sent), "{line}");
    }
}

/// Each kind of answer once, and the kinds with two forms twice.
fn every_kind() -> Vec<DaemonResponse> {
    let session = SessionInfo {
        binding: Default::default(),
        id: 7,
        tab_id: Some("t7".into()),
        workspace: "w".into(),
        folder: "/f".into(),
        branch: None,
        fallback: None,
        pid: Some(1),
        exit: Some(ExitStatus::Signal(9)),
        status: None,
        user_input_seq: 3,
    };
    let found = SearchMatch {
        start: Position { line: 1, column: 2 },
        end: Position { line: 1, column: 4 },
    };
    vec![
        DaemonResponse::Pipeline {
            value: serde_json::json!({"kind": "snapshot", "snapshot": [1, -2, 0.5, null]}),
        },
        DaemonResponse::Ok,
        DaemonResponse::Error {
            message: "no session 7: \"gone\"".into(),
        },
        DaemonResponse::Hello(HelloInfo {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            daemon_pid: 42,
            uptime_secs: 1,
            session_count: 1,
            supports_atomic_delivery: false,
            supports_delivery_auth: false,
            supports_loop_gate: false,
            supports_human_command_steps: false,
        }),
        DaemonResponse::Status(DaemonStatus {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            daemon_pid: 42,
            uptime_secs: 1,
            sessions: vec![session.clone()],
            layout: Some(DaemonLayout {
                snapshot: Some(serde_json::json!({"profile": {}})),
                selected: 0,
                workspaces: vec![DaemonWorkspaceLayout {
                    name: "w".into(),
                    folder: None,
                    selected: 0,
                    tabs: vec![DaemonTabLayout {
                        tab_id: None,
                        folder: None,
                        live: Some(7),
                    }],
                }],
            }),
        }),
        DaemonResponse::SessionSpawned { session },
        DaemonResponse::Resize { changed: true },
        DaemonResponse::Snapshot { snapshot: full() },
        DaemonResponse::Snapshot {
            snapshot: empty_snapshot(),
        },
        DaemonResponse::TailLines {
            lines: vec!["終端".into(), String::new()],
        },
        DaemonResponse::Text {
            text: "a\nb".into(),
        },
        DaemonResponse::ProgramStatus(ProgramStatusReply {
            exit: None,
            status: None,
            user_input_seq: 3,
            folder: "/f".into(),
            branch: Some("main".into()),
            pid: None,
        }),
        DaemonResponse::Prompt {
            prompt: Prompt::Ready,
        },
        DaemonResponse::Matches {
            matches: vec![found],
        },
        DaemonResponse::Found { found: Some(found) },
        DaemonResponse::Found { found: None },
        DaemonResponse::Telemetry { snapshot: None },
        DaemonResponse::Telemetry {
            snapshot: Some(TelemetrySnapshot::default()),
        },
        DaemonResponse::ShutdownAck,
    ]
}

#[test]
fn a_screen_is_read_without_an_allocation_for_each_cell() {
    for (name, screen, marks) in [
        ("plain", plain(200, 60), 0),
        ("full", colourful(200, 60), 120),
    ] {
        let line = screen_line(screen.clone()) + "\n";
        let (mut conn, answers) = answering();
        // The line and the list of cells grow a few times each, and each mark
        // is made and then shared.
        let limit = 100 + 2 * marks;
        for way in ["call", "call_patiently"] {
            answers.send(line.clone().into_bytes()).unwrap();
            let (count, answer) = allocations(|| match way {
                "call" => conn.call(&ASK),
                _ => ask_patiently(&mut conn),
            });
            let DaemonResponse::Snapshot { snapshot } = answer.unwrap() else {
                panic!("{name}, {way}: not a screen");
            };
            assert!(snapshot == screen, "{name}, {way}: another screen");
            assert!(
                count <= limit,
                "{name}, {way}: {count} allocations for {} cells, at most {limit} expected",
                screen.cells.len()
            );
        }
    }
}

#[test]
fn every_kind_of_answer_to_the_question_for_a_screen_is_understood() {
    let lines: Vec<String> = every_kind().iter().map(line_of).collect();
    same_as_the_enum(lines.iter().map(String::as_str));
}

/// What `rustermd` 0.8.1 writes for a screen, to the letter.
const SCREEN_OF_0_8_1: &str = concat!(
    r#"{"kind":"snapshot","snapshot":{"size":{"columns":2,"rows":1},"cells":["#,
    r#"{"character":"終","extra":"️","foreground":{"Rgb":[1,2,3]},"background":{"Indexed":4},"flags":9},"#,
    r#"{"character":"\u0000","foreground":"Default","background":"Default","flags":0}],"#,
    r#""cursor":{"column":0,"row":0,"shape":"Block","blinking":false},"cursor_cell":[0,0],"#,
    r#""title":null,"bells":0,"alternate_screen":false,"bracketed_paste":false,"#,
    r#""application_cursor":false,"mouse_mode":"None","sgr_mouse":false,"#,
    r#""alternate_scroll":true,"keyboard_flags":0,"history":0,"scroll_offset":0,"#,
    r#""exit":{"Code":0},"above_cut":false}}"#
);

#[test]
fn the_screen_of_an_older_rustermd_is_read_and_is_still_written_the_same() {
    let (mut conn, answers) = answering();
    answers
        .send(format!("{SCREEN_OF_0_8_1}\n").into_bytes())
        .unwrap();
    let answer = conn.call(&ASK).unwrap();
    assert_eq!(line_of(&answer), SCREEN_OF_0_8_1);
    let DaemonResponse::Snapshot { snapshot } = answer else {
        panic!("not a screen");
    };
    assert_eq!(snapshot.row_text(0), "終\u{fe0f}");
    assert_eq!(snapshot.exit, Some(ExitStatus::Code(0)));
    same_as_the_enum([SCREEN_OF_0_8_1]);
}

#[test]
fn unknown_fields_another_order_and_odd_answers_are_understood_as_before() {
    let screen = serde_json::to_string(&full()).unwrap();
    let newer = screen
        .replacen(r#"{"size":"#, r#"{"new":{"a":[1,{"b":null}]},"size":"#, 1)
        .replacen(
            r#"{"character":"#,
            r#"{"underline":"Curly","character":"#,
            3,
        );
    assert_ne!(newer, screen);
    same_as_the_enum([
        // More than this version knows, on each level.
        format!(r#"{{"kind":"snapshot","snapshot":{newer},"later":[1.5,"x",{{}}]}}"#).as_str(),
        // The kind behind the screen, in other letters, or as a number.
        &format!(r#"{{"snapshot":{screen},"kind":"snapshot"}}"#),
        &format!(r#"{{"kind":"snap\u0073hot","snapshot":{screen}}}"#),
        &format!(r#"{{"kind":7,"snapshot":{screen}}}"#),
        &format!(r#"["snapshot",{screen}]"#),
        &format!(" \t{{ \"kind\" : \"snapshot\" , \"snapshot\" : {screen} }} "),
        // A screen that is there does not make it the answer.
        &format!(r#"{{"kind":"error","message":"no","snapshot":{screen}}}"#),
        &format!(r#"{{"kind":"ok","snapshot":{screen}}}"#),
        &format!(r#"{{"kind":"picture","snapshot":{screen}}}"#),
        &format!(r#"{{"snapshot":{screen}}}"#),
        // Something twice, nothing, or something else.
        &format!(r#"{{"kind":"snapshot","kind":"snapshot","snapshot":{screen}}}"#),
        &format!(r#"{{"kind":"snapshot","snapshot":{screen},"snapshot":{screen}}}"#),
        &format!(r#"{{"kind":"snapshot","snapshot":{screen}}} {{}}"#),
        r#"{"kind":"snapshot","snapshot":null}"#,
        r#"{"kind":"snapshot"}"#,
        r#"{"kind":"error"}"#,
        "{}",
        "[]",
        "null",
        "",
    ]);
}

/// Every place of a small answer cut off, left out or replaced, one at a time.
#[test]
fn a_broken_answer_is_understood_as_before() {
    let mut small = full();
    small.size = Size {
        columns: 2,
        rows: 1,
    };
    small.cells = small.cells[..2].into();
    // They stay inside, so that they are compared too.
    let cursor = small.cursor.as_mut().unwrap();
    (cursor.column, cursor.row) = (1, 0);
    small.cursor_cell = Some((1, 0));
    small.links[0].end = 1;
    small.above = small.above[..1].into();
    small.below = Arc::new([]);
    let line = screen_line(small);
    let places: Vec<usize> = line.char_indices().map(|(at, _)| at).collect();
    let mut broken = Vec::new();
    for &at in &places {
        let (before, from) = line.split_at(at);
        let after = &from[from.chars().next().unwrap().len_utf8()..];
        broken.push(before.to_owned());
        broken.push(format!("{before}{after}"));
        for other in ["x", "\"", "9", "-", "}", ",", "\\", " "] {
            broken.push(format!("{before}{other}{after}"));
        }
    }
    same_as_the_enum(broken.iter().map(String::as_str));
}

#[test]
fn an_answer_that_ends_early_or_is_no_text_is_an_error() {
    let line = screen_line(full());
    let half = line.as_bytes()[..line.len() / 2].to_vec();
    let mut no_text = line.clone().into_bytes();
    let title = line.find("made-up").unwrap();
    no_text[title] = 0xff;
    no_text.push(b'\n');
    let kind = |answer: io::Result<DaemonResponse>| answer.unwrap_err().kind();

    // `rustermd` hangs up in the middle of the line.
    let (mut conn, answers) = answering();
    answers.send(half.clone()).unwrap();
    drop(answers);
    assert_eq!(kind(conn.call(&ASK)), io::ErrorKind::InvalidData);
    let (mut conn, answers) = answering();
    answers.send(half).unwrap();
    drop(answers);
    let patiently = ask_patiently(&mut conn);
    assert_eq!(kind(patiently), io::ErrorKind::UnexpectedEof);

    let (mut conn, answers) = answering();
    answers.send(no_text.clone()).unwrap();
    answers.send(no_text.clone()).unwrap();
    let patiently = ask_patiently(&mut conn);
    assert_eq!(kind(patiently), io::ErrorKind::InvalidData);
    assert_eq!(kind(conn.call(&ASK)), io::ErrorKind::InvalidData);
}

/// The screen of 0.8.1 with another first character, written as `character`,
/// and with this title.
fn written(character: &str, title: &str) -> String {
    let line =
        SCREEN_OF_0_8_1
            .replacen("終", character, 1)
            .replacen("null", &format!("\"{title}\""), 1);
    assert!(line.contains(&format!("\"title\":\"{title}\"")));
    line
}

#[test]
fn a_character_is_read_in_each_way_to_write_it() {
    let bell = written("終", r"a\u0007b\ud83d\ude00");
    for line in [
        written("😀", "a\u{7f}😀"),
        written(r"\ud83d\ude00", "😀"),
        written(r"\uD83D\uDE00", r"\u7d42"),
        bell.clone(),
    ] {
        same_as_the_enum([line.as_str()]);
        let first = straight(&line).cells[0].character;
        assert_eq!(first, if line == bell { '終' } else { '😀' }, "{line}");
    }
    assert_eq!(straight(&bell).title.as_deref(), Some("a\u{7}b😀"));

    // Half of a pair, two characters in a cell, or a control character as it is.
    for line in [
        written(r"\ud83d", "x"),
        written(r"\ude00", "x"),
        written("終", r"\ud83d"),
        written("終", r"\ude00\ud83d"),
        written("終", r"\ud83dx"),
        written("ab", "x"),
        written("", "x"),
        written("\u{1}", "x"),
        written("終", "a\tb"),
        written("終", "a\u{1b}b"),
    ] {
        same_as_the_enum([line.as_str()]);
        assert!(ASK.read_answer(&line).is_err(), "{line}");
    }
}

/// What a field holds that this version does not know is only skipped.
#[test]
fn what_is_in_an_unknown_field_is_not_checked() {
    let with = |value: &str| {
        let new = format!(r#"{{"new":{value},"size":"#);
        SCREEN_OF_0_8_1.replacen(r#"{"size":"#, &new, 1)
    };
    for value in [r#""\ud83d""#, r#"{"a":["\ude00"]}"#, "1e999"] {
        let line = with(value);
        assert!(straight(&line) == straight(SCREEN_OF_0_8_1), "{value}");
        assert!(as_the_enum(&line).is_err(), "{value}");
    }
    // It must be JSON all the same.
    for value in ["\"\u{1}\"", r#""\x""#, "tru", "[1,]"] {
        let line = with(value);
        same_as_the_enum([line.as_str()]);
        assert!(ASK.read_answer(&line).is_err(), "{value}");
    }
}

/// [`full`] with one change.
fn changed(change: impl FnOnce(&mut Snapshot)) -> Snapshot {
    let mut screen = full();
    change(&mut screen);
    screen
}

fn with_size(columns: u16, rows: u16) -> Snapshot {
    changed(|screen| screen.size = Size { columns, rows })
}

/// Screens whose cells are not `columns * rows`.
fn of_a_wrong_size() -> Vec<Snapshot> {
    let empty = |mut screen: Snapshot| {
        screen.cells = Arc::new([]);
        screen
    };
    vec![
        with_size(0, 2),
        with_size(4, 0),
        with_size(0, 0),
        empty(with_size(0, 2)),
        empty(with_size(4, 0)),
        empty(with_size(0, 0)),
        empty(full()),
        with_size(4, 1),
        with_size(4, 3),
        with_size(3, 2),
        with_size(u16::MAX, u16::MAX),
        changed(|screen| screen.cells = screen.cells[1..].into()),
        changed(|screen| screen.cells = [&screen.cells[..], &screen.cells[..1]].concat().into()),
    ]
}

#[test]
fn a_screen_of_a_wrong_size_is_refused_and_the_next_answer_is_read() {
    let good = screen_line(full()) + "\n";
    for wrong in of_a_wrong_size() {
        let (size, count) = (wrong.size, wrong.cells.len());
        let json = serde_json::to_string(&wrong).unwrap();
        // Read straight, and as the enum.
        for line in [
            format!("{}\n", screen_line(wrong)),
            format!("[\"snapshot\",{json}]\n"),
        ] {
            let (mut conn, answers) = answering();
            for _ in 0..2 {
                answers.send(line.clone().into_bytes()).unwrap();
                answers.send(good.clone().into_bytes()).unwrap();
            }
            let mut ask = |patiently| match patiently {
                true => ask_patiently(&mut conn),
                false => conn.call(&ASK),
            };
            for patiently in [false, true] {
                let what = format!("{size:?}, {count} cells, patiently: {patiently}");
                match ask(patiently) {
                    Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{what}"),
                    Ok(_) => panic!("{what}: taken for a screen"),
                }
                let next = ask(patiently);
                let Ok(DaemonResponse::Snapshot { snapshot }) = next else {
                    panic!("{what}: then {next:?}");
                };
                assert!(snapshot == full(), "{what}");
            }
        }
    }
}

#[test]
fn what_does_not_fit_the_screen_is_left_out_and_the_rest_is_kept() {
    let link = |row, start, end| LinkRun {
        row,
        start,
        end,
        uri: "https://example.com/".into(),
    };
    let at = |column, row| {
        let shape = CursorShape::Bar;
        let cursor = Cursor {
            column,
            row,
            shape,
            blinking: true,
        };
        (Some(cursor), Some((column, row)))
    };
    let cursor = |(cursor, cell)| {
        changed(|screen| {
            screen.cursor = cursor;
            screen.cursor_cell = cell;
        })
    };
    let links = |links| changed(|screen| screen.links = links);
    let offset = |offset| changed(|screen| screen.scroll_offset = offset);
    // 4 columns, 2 rows and 120 lines of history.
    let fits = [
        cursor(at(3, 1)),
        cursor((None, Some((0, 0)))),
        cursor((at(0, 0).0, None)),
        links(vec![link(0, 3, 3), link(1, 0, 3)]),
        offset(120),
    ];
    for screen in fits {
        assert!(straight(&screen_line(screen.clone())) == screen);
    }
    let last = u16::MAX;
    let corrected = [
        (cursor(at(4, 1)), cursor((None, None))),
        (cursor(at(3, 2)), cursor((None, None))),
        (cursor(at(last, last)), cursor((None, None))),
        (cursor((None, Some((0, 2)))), cursor((None, None))),
        // One of the two is right.
        (
            cursor((at(0, 9).0, Some((1, 1)))),
            cursor((None, Some((1, 1)))),
        ),
        (
            cursor((at(1, 1).0, Some((9, 0)))),
            cursor((at(1, 1).0, None)),
        ),
        (
            links(vec![
                link(0, 0, 4),
                link(0, 1, 2),
                link(1, 3, 2),
                link(1, last, last),
                link(1, 0, 0),
                link(2, 0, 1),
                link(last, 0, 1),
            ]),
            links(vec![link(0, 1, 2), link(1, 0, 0)]),
        ),
        (offset(121), offset(120)),
        (offset(usize::MAX), offset(120)),
    ];
    for (sent, expected) in corrected {
        let line = screen_line(sent);
        assert!(straight(&line) == expected, "{line}");
        let json = line.split_once(r#""snapshot":"#).unwrap().1;
        let other = format!("[\"snapshot\",{}]", &json[..json.len() - 1]);
        assert!(straight(&other) == expected, "{other}");
    }
}

/// A `rustermd` at a socket whose answer for a screen is the line in the lock.
fn serving(socket: &Path, line: &Arc<Mutex<String>>) {
    let _ = fs::remove_file(socket);
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let line = Arc::clone(line);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let line = Arc::clone(&line);
            thread::spawn(move || {
                let mut stream = stream.unwrap();
                for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let Ok(request) = request else { return };
                    let answer = match serde_json::from_str(&request).unwrap() {
                        DaemonRequest::Snapshot { .. } => line.lock().unwrap().clone(),
                        DaemonRequest::Hello { .. } => line_of(&DaemonResponse::Hello(HelloInfo {
                            protocol_version: DAEMON_PROTOCOL_VERSION,
                            daemon_pid: 1,
                            uptime_secs: 1,
                            session_count: 1,
                            supports_atomic_delivery: false,
                            supports_delivery_auth: false,
                            supports_loop_gate: false,
                            supports_human_command_steps: false,
                        })),
                        _ => line_of(&DaemonResponse::TailLines {
                            lines: vec!["a line".into()],
                        }),
                    };
                    if stream.write_all(format!("{answer}\n").as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
}

#[test]
fn a_tab_shows_its_last_screen_until_a_good_one_comes() {
    let socket = std::env::temp_dir().join(format!("hg-size-{}.sock", std::process::id()));
    let line = Arc::new(Mutex::new(screen_line(full())));
    serving(&socket, &line);
    let client = Arc::new(DaemonClient::connect(&socket).unwrap());
    let tab = DaemonSessionTransport::unread(Arc::clone(&client), 7, None);
    assert!(*tab.snapshot() == full());
    for (index, wrong) in of_a_wrong_size().into_iter().enumerate() {
        let shown = tab.snapshot();
        *line.lock().unwrap() = screen_line(wrong);
        assert!(*tab.snapshot() == *shown, "{index}");
        // Another question still gets its own answer.
        assert_eq!(client.tail_lines(7, 1).unwrap(), ["a line"], "{index}");
        let next = changed(|screen| screen.bells = index as u64 + 2);
        *line.lock().unwrap() = screen_line(next.clone());
        assert!(*tab.snapshot() == next, "{index}");
    }
    let _ = fs::remove_file(&socket);
}

/// The screen as the window reads it.
fn straight(line: &str) -> Snapshot {
    match ASK.read_answer(line).unwrap() {
        DaemonResponse::Snapshot { snapshot } => snapshot,
        other => panic!("not a screen: {other:?}"),
    }
}

/// The screen read as the enum, as it was before (#314).
fn tagged(line: &str) -> Snapshot {
    match serde_json::from_str(line).unwrap() {
        DaemonResponse::Snapshot { snapshot } => snapshot,
        other => panic!("not a screen: {other:?}"),
    }
}

/// The whole question as it was before (#314), on a connection that stays.
fn asked_as_the_enum(conn: &mut RpcConn, id: SessionId) -> Snapshot {
    let mut question = serde_json::to_vec(&DaemonRequest::Snapshot {
        id,
        forms: Vec::new(),
    })
    .unwrap();
    question.push(b'\n');
    conn.writer.write_all(&question).unwrap();
    let mut line = String::new();
    conn.reader.read_line(&mut line).unwrap();
    tagged(line.trim())
}

/// The median and the 90 % value of the time of a step.
#[derive(Default)]
struct Times(Vec<Duration>);

impl Times {
    fn of<T>(&mut self, work: impl FnOnce() -> T) {
        let start = Instant::now();
        let value = black_box(work());
        self.0.push(start.elapsed());
        drop(value);
    }

    fn at(&self, percent: usize) -> f64 {
        let mut times = self.0.clone();
        times.sort();
        times[times.len() * percent / 100].as_secs_f64() * 1000.0
    }
}

fn load() -> f64 {
    let mut load = [0.0];
    // SAFETY: there is room for the one value that is asked for.
    unsafe { libc::getloadavg(load.as_mut_ptr(), 1) };
    load[0]
}

/// What a program prints to leave this screen in a terminal, and then a title.
fn print_of(screen: &Snapshot) -> String {
    let sgr = |colour: Color, base: u8| match colour {
        Color::Default => format!("{}", base + 9),
        Color::Indexed(index) => format!("{};5;{index}", base + 8),
        Color::Rgb(r, g, b) => format!("{};2;{r};{g};{b}", base + 8),
    };
    let mut out = String::new();
    for row in 0..screen.size.rows {
        write!(out, "\x1b[{};1H", row + 1).unwrap();
        for cell in screen.row(row).iter().filter(|cell| cell.character != '\0') {
            let (front, back) = (sgr(cell.foreground, 30), sgr(cell.background, 40));
            write!(out, "\x1b[{front};{back}m{}", cell.character).unwrap();
            out.push_str(cell.extra.as_deref().unwrap_or_default());
        }
    }
    out.push_str("\x1b]0;printed\x07");
    out
}

/// What reading the answer with a screen costs. Both ways take turns in one
/// process, so a busy machine slows both; the load is printed beside them.
///
/// cargo test --release --lib measure_the_answer -- --ignored --nocapture
#[test]
#[ignore = "a measurement"]
fn measure_the_answer_with_a_screen() {
    let socket = PathBuf::from(format!("/tmp/hg-measure-{}.sock", std::process::id()));
    let printed = socket.with_extension("screen");
    let server = DaemonServer::start(&socket).unwrap();
    let client = DaemonClient::connect(&socket).unwrap();
    let mut before = RpcConn::connect(&socket).unwrap();
    for (name, made_up) in [
        ("120x40", plain(120, 40)),
        ("200x60", plain(200, 60)),
        ("200x60, colours and Chinese", colourful(200, 60)),
    ] {
        fs::write(&printed, print_of(&made_up)).unwrap();
        let mut options = SpawnOptions::new("/bin/sh", "/")
            .args(["-c", "cat \"$1\"; read x", "sh"])
            .args([&printed])
            .env("PATH", "/usr/bin:/bin")
            .size(made_up.size.columns, made_up.size.rows);
        options.alone();
        let request = SpawnSessionRequest::from_options("measure".into(), options, false);
        let id = client.spawn_session(request).unwrap().id;
        let end = Instant::now() + Duration::from_secs(60);
        while client.snapshot(id).unwrap().title.as_deref() != Some("printed") {
            assert!(Instant::now() < end, "the screen did not come");
            thread::sleep(Duration::from_millis(20));
        }

        let screen = client.snapshot(id).unwrap();
        let line = screen_line(screen.clone());
        assert!(tagged(&line) == straight(&line));
        let (by_tag, _) = allocations(|| tagged(&line));
        let (by_type, _) = allocations(|| straight(&line));
        let (question, _) = allocations(|| client.snapshot(id));
        let answer = DaemonResponse::Snapshot {
            snapshot: screen.clone(),
        };
        let other = straight(&line);

        let load_before = load();
        let mut times: [Times; 6] = Default::default();
        let [whole_tag, whole, tag, typed, write, compare] = &mut times;
        for round in 0..300 {
            // Neither of the two always goes first.
            if round % 2 == 0 {
                whole_tag.of(|| asked_as_the_enum(&mut before, id));
                whole.of(|| client.snapshot(id).unwrap());
                tag.of(|| tagged(&line));
                typed.of(|| straight(&line));
            } else {
                whole.of(|| client.snapshot(id).unwrap());
                whole_tag.of(|| asked_as_the_enum(&mut before, id));
                typed.of(|| straight(&line));
                tag.of(|| tagged(&line));
            }
            write.of(|| serde_json::to_vec(&answer));
            compare.of(|| screen == other);
        }
        println!(
            "{name}: {} bytes, load {load_before:.0} to {:.0}",
            line.len(),
            load()
        );
        println!("  allocations: enum {by_tag}, straight {by_type}, whole question {question}");
        let names = [
            "whole question, read as enum",
            "whole question",
            "read as enum",
            "read straight",
            "write",
            "compare",
        ];
        for (name, times) in names.iter().zip(&times) {
            println!(
                "  {name}: {:.2} ms, 90 %: {:.2} ms",
                times.at(50),
                times.at(90)
            );
        }
        client.close_session(id).unwrap();
    }
    let _ = fs::remove_file(&printed);
    server.shutdown();
    server.join();
}

#[path = "daemon_socket_tests.rs"]
mod socket;

#[path = "daemon_runs_tests.rs"]
mod runs;
