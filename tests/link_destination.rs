//! ⌘ held over an OSC 8 link whose text is not its address: the box with the
//! destination, and a click that opens what the box says (#116). The rules are
//! in docs/terminal-input-and-rendering.md, "The destination of an OSC 8 link".
//!
//! A script stands in for `/usr/bin/open`, and the home folder is an empty one.

mod support;

use std::time::{Duration, Instant};

use support::held::{
    cursor, event, find, keys, lines, opened, over, place, window, A_WHILE, COMMAND, NONE, NOTHING,
};
use support::{Scratch, Window, PATIENCE};
use surface::Rect;
use surface_app::{CursorStyle, Event, PointerPhase};

const BOX: &str = "link-destination-0";

/// A link as a program writes it. `printf %b` reads the escapes.
fn osc(uri: &str, text: &str) -> String {
    format!("\\033]8;;{uri}\\033\\\\{text}\\033]8;;\\033\\\\")
}

/// Prints `text` with its escapes, as one line. It has no single quotes.
fn print(text: &str) -> String {
    format!("printf '%b\\n' '{text}'; ")
}

fn showing(text: &str) -> Window {
    window(&format!("{}echo READY; read x", print(text)))
}

/// Runs `script` when the terminal has the size of the window. It starts with
/// another one, so a script that reads the size at once can get that.
fn sized(script: &str) -> Window {
    let mut window = window(&format!(
        "stty -echo; echo READY; read x; printf '\\033[H\\033[2J'; {script}"
    ));
    window.enter();
    window.see("SIZED");
    window.settle(Duration::from_millis(100));
    window.draw();
    window
}

/// What the box says to a screen reader, and what it draws, line by line.
fn shown(window: &Window) -> Option<String> {
    if !window.has(BOX) {
        return None;
    }
    let dom = window.runtime().dom();
    let drawn: String = (0..)
        .map(|line| format!("{BOX}-{line}"))
        .take_while(|id| window.has(id))
        .map(|id| {
            let node = dom.get(dom.by_id(&id).unwrap()).unwrap();
            node.text_value().expect("a line of the box").to_owned()
        })
        .collect();
    let named = window.name(BOX);
    assert_eq!(drawn, named, "the box draws all of what it is named");
    Some(named)
}

fn bounds(window: &Window, id: &str) -> Rect {
    let node = window.runtime().dom().by_id(id).expect(id);
    window.runtime().computed().expect("a layout").nodes[node.index()].bounds
}

/// ⌘+Click on a cell, with no move before it.
fn click(window: &mut Window, column: u32, row: u32) {
    let at = place(window.runtime(), 0, column, row);
    window.runtime_mut().dispatch_modifiers(COMMAND).unwrap();
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        event(window.runtime_mut(), phase, at, COMMAND);
        window.draw();
    }
}

/// The box has to be there for a moment before a press opens anything.
fn read_box(window: &mut Window) {
    std::thread::sleep(Duration::from_millis(350));
    window.draw();
}

/// What the program that opens was told since `before` lines.
fn told(before: usize) -> Vec<String> {
    let log = std::fs::read_to_string(opened()).unwrap();
    log.lines().skip(before).map(str::to_owned).collect()
}

fn wait_told_matching(window: &mut Window, what: &str, pred: impl Fn(&String) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !told(0).iter().any(&pred) {
        assert!(Instant::now() < deadline, "no {what:?} in {:?}", told(0));
        window.settle(Duration::from_millis(20));
    }
}

fn wait_told(window: &mut Window, what: &str) {
    wait_told_matching(window, what, |line| line == what);
}

fn was_told(part: &str) -> bool {
    told(0).iter().any(|line| line.contains(part))
}

#[test]
fn the_destination_is_shown_while_command_is_held() {
    let to = "https://example.org/a/different/place?from=agent";
    let mut window = showing(&format!(
        "  See {} for details.",
        osc(to, "the pull request")
    ));
    let (column, row) = find(&window, "the pull request");
    over(&mut window, column + 2, row, NONE);
    assert_eq!(shown(&window), None);

    // The pointer is still.
    keys(&mut window, COMMAND);
    assert_eq!(shown(&window).as_deref(), Some(to));
    assert_eq!(lines(&window), ["the pull request"]);
    assert_eq!(cursor(&window, column + 2, row), CursorStyle::Pointer);

    keys(&mut window, NONE);
    assert_eq!(shown(&window), None);
    assert_eq!(lines(&window), NOTHING);

    // Beside it, out of the window, and without the focus.
    over(&mut window, column + 2, row, COMMAND);
    assert!(shown(&window).is_some());
    over(&mut window, column + 20, row, COMMAND);
    assert_eq!(shown(&window), None);
    over(&mut window, column + 2, row, COMMAND);
    assert!(shown(&window).is_some());
    window.runtime_mut().dispatch(Event::PointerLeave).unwrap();
    window.draw();
    assert_eq!(shown(&window), None);
    over(&mut window, column + 2, row, COMMAND);
    assert!(shown(&window).is_some());
    window.runtime_mut().window_deactivated().unwrap();
    window.draw();
    assert_eq!(shown(&window), None);
}

/// The string in the frame is the string that the program that opens gets.
#[test]
fn a_click_opens_exactly_what_the_box_says() {
    for (number, (uri, wanted)) in [
        ("https://example.org/open/N?a=1&b=%2F#c", None),
        ("http://example.org:8080/open/N", None),
        ("https://xn--fsq.example/open/N", None),
        // Not ASCII: shown and opened as it is sent.
        (
            "https://example.org/open/N/中",
            Some("https://example.org/open/N/%E4%B8%AD"),
        ),
        (
            "https://example.org/open/N?q=\u{202e}gpj",
            Some("https://example.org/open/N?q=%E2%80%AEgpj"),
        ),
        (
            "https://example.org/open/N/\u{200b}x",
            Some("https://example.org/open/N/%E2%80%8Bx"),
        ),
        (
            "https://example.org/open/N/{a}|b",
            Some("https://example.org/open/N/%7Ba%7D%7Cb"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let uri = uri.replace('N', &number.to_string());
        let wanted = wanted.map_or(uri.clone(), |to| to.replace('N', &number.to_string()));
        let mut window = showing(&osc(&uri, "a harmless text"));
        over(&mut window, 3, 0, COMMAND);
        let said = shown(&window).unwrap_or_else(|| panic!("no box for {uri:?}"));
        assert_eq!(said, wanted);
        read_box(&mut window);
        click(&mut window, 3, 0);
        wait_told(&mut window, &said);
    }
}

#[test]
fn a_press_before_the_destination_was_shown_opens_nothing() {
    let to = "https://example.org/first-press";
    let mut window = showing(&osc(to, "the page"));
    assert_eq!(shown(&window), None);
    click(&mut window, 3, 0);
    window.settle(A_WHILE);
    assert!(!was_told("/first-press"));
    // It is there now, and the next one opens it.
    assert_eq!(shown(&window).as_deref(), Some(to));
    read_box(&mut window);
    click(&mut window, 3, 0);
    wait_told(&mut window, to);
}

/// The other link comes under a still pointer, and the frame with its box is
/// not drawn yet.
#[test]
fn the_box_follows_the_output_under_a_still_pointer() {
    let (one, two) = ("https://example.org/one", "https://example.org/two");
    let mut window = window(&format!(
        "stty -echo; {}echo READY; read x; printf '\\033[H\\033[K'; {}\
         printf '\\033[6;1HTWO'; read x; printf '\\033[H\\033[Kplain text\\033[6;1HEND'; read x",
        print(&osc(one, "the page")),
        print(&osc(two, "the page")),
    ));
    over(&mut window, 3, 0, COMMAND);
    assert_eq!(shown(&window).as_deref(), Some(one));
    window.enter();
    window.see("TWO");
    window.wait("the other destination", |w| {
        shown(w).as_deref() == Some(two)
    });
    window.enter();
    window.see("END");
    window.wait("no box", |w| shown(w).is_none());
}

#[test]
fn a_refused_destination_shows_nothing_and_opens_nothing() {
    for uri in [
        "ftp://example.org/refused",
        "javascript:alert(refused)",
        "ssh://refused.example/",
        "mailto:refused@example.org",
        "https:///refused",
        // A name before the host.
        "https://example.com@refused.example/",
        "https://example.com:443@refused.example/",
        // Look-alike, invisible and right-to-left characters in a host.
        "https://ex\u{430}mple.org/refused",
        "https://exam\u{200b}ple.org/refused",
        "https://\u{202e}gro.elpmaxe/refused",
        "https://\u{5d0}.example/refused",
        "https://example.com。refused.example/",
        "https://example.com%2erefused.example/",
        "https://example.com\\\\@refused.example/",
        "https://example.org/a b/refused",
        // Files.
        "file://refused.example/etc/hosts",
        "file:etc/refused",
        "file:///etc/hosts?refused",
        "file:///etc/hosts#refused",
        "file:///no/such/refused",
        "file:///etc/hosts%0Arefused",
        "file:///etc/hosts%E2%80%AErefused",
        "file:///etc/%FFrefused",
        "file:///net/refused.example/x",
        "file:///Network/refused",
    ] {
        let mut window = showing(&osc(uri, "a harmless text"));
        over(&mut window, 3, 0, COMMAND);
        window.settle(Duration::from_millis(150));
        window.draw();
        assert_eq!(shown(&window), None, "{uri:?}");
        assert_eq!(lines(&window), NOTHING, "{uri:?}");
        assert_eq!(cursor(&window, 3, 0), CursorStyle::Text, "{uri:?}");
        click(&mut window, 3, 0);
        click(&mut window, 3, 0);
    }
    let mut window = showing("the end");
    window.settle(A_WHILE);
    assert!(!was_told("refused"), "{:?}", told(0));
    assert!(!told(0).iter().any(|line| line.contains("/etc/hosts")));
}

#[test]
fn a_file_is_shown_decoded_and_opens_as_a_path_in_the_text_does() {
    let dir = Scratch::new("link-destination-file");
    let folder = dir.folder("a project");
    let encoded = folder.display().to_string().replace(' ', "%20");
    for name in ["notes 中文.txt", "run.command", "gone.txt"] {
        std::fs::write(folder.join(name), "echo x\n").unwrap();
    }
    for (host, file, name) in [
        ("", "notes%20%E4%B8%AD%E6%96%87.txt", "notes 中文.txt"),
        ("localhost", "run.command", "run.command"),
    ] {
        let path = folder.join(name).display().to_string();
        let mut window = showing(&osc(&format!("file://{host}{encoded}/{file}"), "the notes"));
        over(&mut window, 3, 0, COMMAND);
        window.wait("the path", |w| shown(w).as_deref() == Some(path.as_str()));
        assert_eq!(lines(&window), ["the notes"]);
        read_box(&mut window);
        click(&mut window, 3, 0);
        // What could run is only revealed, as for a path in the text. Whether a
        // text file is too, the default application of this Mac decides.
        let revealed = format!("-R {path}");
        if name == "run.command" {
            wait_told(&mut window, &revealed);
        } else {
            wait_told_matching(&mut window, "the file", |line| {
                *line == path || *line == revealed
            });
        }
    }

    // It is gone when the button goes down.
    let gone = folder.join("gone.txt");
    let mut window = showing(&osc(&format!("file://{encoded}/gone.txt"), "the notes"));
    over(&mut window, 3, 0, COMMAND);
    window.wait("the path", |w| shown(w).is_some());
    read_box(&mut window);
    std::fs::remove_file(&gone).unwrap();
    click(&mut window, 3, 0);
    window.settle(A_WHILE);
    assert!(!was_told("gone.txt"));
}

#[test]
fn the_box_is_below_the_link_or_above_it_at_the_bottom_and_all_of_it_is_there() {
    let long = format!("https://example.org/{}end", "0123456789/".repeat(30));
    let short = "https://example.org/short";
    let mut window = sized(&format!(
        "{}n=$(($(stty size | cut -d' ' -f1) - 3)); \
         i=0; while [ $i -lt $n ]; do echo; i=$((i + 1)); done; echo SIZED; printf '%b' '{}'; read x",
        print(&osc(&long, "at the top")),
        osc(&long, "at the bottom"),
    ));
    let screen = bounds(&window, "terminal-screen-0");
    let height = |w: &Window| place(w.runtime(), 0, 0, 1).1 - place(w.runtime(), 0, 0, 0).1;
    for (text, below) in [("at the top", true), ("at the bottom", false)] {
        let (column, row) = find(&window, text);
        over(&mut window, column + 2, row, COMMAND);
        assert_eq!(shown(&window).as_deref(), Some(long.as_str()), "{text}");
        let of_box = bounds(&window, BOX);
        let middle = place(window.runtime(), 0, column, row).1;
        let half = height(&window) / 2.;
        if below {
            assert!(of_box.y >= middle + half, "{of_box:?} covers {text}");
        } else {
            assert!(
                of_box.y + of_box.height <= middle - half,
                "{of_box:?} covers {text}"
            );
        }
        assert!(of_box.width <= 520.);
        let inside = |r: Rect| {
            r.x >= screen.x
                && r.y >= screen.y
                && r.x + r.width <= screen.x + screen.width
                && r.y + r.height <= screen.y + screen.height
        };
        assert!(inside(of_box), "{of_box:?} in {screen:?}");
        for line in (0..)
            .map(|line| format!("{BOX}-{line}"))
            .take_while(|id| window.has(id))
        {
            let line = bounds(&window, &line);
            assert!(line.x >= of_box.x && line.x + line.width <= of_box.x + of_box.width);
            assert!(line.y >= of_box.y && line.y + line.height <= of_box.y + of_box.height);
        }
    }

    // A box that has no room is not shown in part, and the link is refused.
    let huge = format!("https://example.org/huge/{}", "x".repeat(1900));
    let mut window = showing(&format!(
        "{} {}",
        osc(&huge, "the page"),
        osc(short, "other")
    ));
    over(&mut window, 3, 0, COMMAND);
    let had_room = shown(&window);
    assert!(had_room.is_none() || had_room.as_deref() == Some(huge.as_str()));
    window.resize(620., 300.);
    window.settle(Duration::from_millis(300));
    window.draw();
    over(&mut window, 4, 0, COMMAND);
    assert_eq!(shown(&window), None);
    assert_eq!(lines(&window), NOTHING);
    click(&mut window, 4, 0);
    click(&mut window, 4, 0);
    window.settle(A_WHILE);
    assert!(!was_told("/huge/"));
}

/// The pointer that moves on into the box is over the text under it.
#[test]
fn the_box_takes_no_pointer_input() {
    let mut window = window(&format!(
        "{}echo; echo 'https://example.com/under-the-box and more text'; \
         echo 'https://example.com/under-the-box and more text'; echo READY; read x",
        print(&osc("https://example.org/over", "the page"))
    ));
    over(&mut window, 3, 0, COMMAND);
    let of_box = bounds(&window, BOX);
    let under = (1..4)
        .find(|&row| {
            let (x, y) = place(window.runtime(), 0, 3, row);
            of_box.contains(x, y) && row >= 2
        })
        .expect("a row under the box");
    over(&mut window, 3, under, COMMAND);
    assert_eq!(shown(&window), None);
    assert_eq!(lines(&window), ["https://example.com/under-the-box"]);
}

#[test]
fn a_link_whose_text_is_its_address_has_an_underline_and_no_box() {
    let address = "https://example.com/itself";
    let mut window = showing(&osc(address, address));
    over(&mut window, 3, 0, COMMAND);
    assert_eq!(lines(&window), [address]);
    assert_eq!(shown(&window), None);
    click(&mut window, 3, 0);
    wait_told(&mut window, address);
}

/// What Claude Code 2.1.358 wrote in 80 columns: it broke the address itself,
/// and each row carries all of it.
#[test]
fn a_long_address_that_claude_code_breaks_opens_whole_from_both_rows() {
    let whole = "https://example.com/team/project/pull/112/files?diff=unified&w=1&page=2";
    let mut window = sized(&format!(
        "c=$(stty size | cut -d' ' -f2); printf \"%$((c - 51))s\" ''; {}printf '  '; {}\
         echo SIZED; read x",
        print(&osc(
            whole,
            "https://example.com/team/project/pull/112/files?dif"
        )),
        print(&format!("{} and more", osc(whole, "f=unified&w=1&page=2"))),
    ));
    let (column, row) = find(&window, "https://example.com");
    for (column, row) in [(column + 4, row), (5, row + 1)] {
        over(&mut window, column, row, COMMAND);
        assert_eq!(lines(&window).concat(), whole);
        assert_eq!(shown(&window), None);
    }
    click(&mut window, 5, row + 1);
    wait_told(&mut window, whole);
}

/// The label of a link that wraps is one link, and the box is under its end.
#[test]
fn a_text_over_two_rows_is_one_link() {
    let text = "a long text ".repeat(12);
    let to = "https://example.org/two-rows";
    let mut window = showing(&osc(to, text.trim_end()));
    let rows = window.grid().rows();
    assert!(rows > 4);
    over(&mut window, 3, 0, COMMAND);
    assert_eq!(shown(&window).as_deref(), Some(to));
    let last = lines(&window).len() as u32;
    assert!(last >= 2, "{:?}", lines(&window));
    let end = place(window.runtime(), 0, 0, last - 1).1;
    assert!(bounds(&window, BOX).y > end);
}
