//! The window with a running program. The helpers are in `support`.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusterm::terminal::SpawnOptions;
use rusterm::Launch;
use support::*;
use surface::CellGrid;
use surface_app::{Key, Modifiers, PointerButton, PointerPhase, ScrollInput};

#[test]
fn the_terminal_has_the_keyboard_from_the_start() {
    let mut window = Window::sh("read line; echo \"got:$line\"");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.type_text("你好 rusterm");
    window.enter();
    let grid = window.see("got:你好 rusterm");
    assert!(
        grid.text().contains("你好"),
        "a wide character is one character of text"
    );
    // The input stays empty, so the next text is not sent twice.
    assert_eq!(
        window.runtime().editor("terminal-input-0").unwrap().value(),
        ""
    );
}

#[test]
fn keys_reach_the_program() {
    let mut window = Window::sh("stty -echo -icanon -icrnl; echo ready; exec cat -v");
    window.see("ready");
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    assert_eq!(
        window.key(Key::ArrowUp, Modifiers::default()),
        Routed::Handler
    );
    assert_eq!(window.key(Key::Tab, Modifiers::default()), Routed::Handler);
    assert_eq!(
        window.key(Key::Character("a".into()), control),
        Routed::Handler
    );
    window.type_text("z");
    window.see("^[[A");
    window.see("^Az");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
}

#[test]
fn the_grid_follows_the_window() {
    let mut window = Window::sh("while read line; do stty size; done");
    let before = window.grid();
    window.enter();
    window.see(&format!("{} {}", before.rows(), before.columns()));
    let smaller = (700., 400.);
    window.draw_at(smaller.0, smaller.1);
    let after = window.grid();
    assert!(
        after.columns() < before.columns() && after.rows() < before.rows(),
        "{}x{} {}x{}",
        before.columns(),
        before.rows(),
        after.columns(),
        after.rows()
    );
    window.enter();
    window.see_at(smaller, &format!("{} {}", after.rows(), after.columns()));
}

#[test]
fn a_drag_selects_text_that_command_c_copies() {
    let mut window = Window::sh("echo 'hello world'; read line");
    window.see("hello world");
    window.pointer(down, 0., 0.);
    window.pointer(moved, 4., 0.);
    window.pointer(up, 4., 0.);
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("hello".into())));
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    // A tap clears the selection, and nothing replaces the clipboard.
    window.clipboard.set_text("kept").unwrap();
    window.pointer(down, 2., 0.);
    window.pointer(up, 2., 0.);
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("kept".into())));
}

#[test]
fn output_during_a_drag_does_not_move_where_it_started() {
    let go = std::env::temp_dir().join(format!("rusterm-drag-{}", std::process::id()));
    let _ = std::fs::remove_file(&go);
    let mut window = Window::sh(&format!(
        "echo 'hello world'; while [ ! -e '{}' ]; do sleep 0.02; done; \
         i=0; while [ $i -lt 100 ]; do echo line-$i; i=$((i+1)); done; read x",
        go.display()
    ));
    window.see("hello world");
    window.pointer(down, 0., 0.);
    window.pointer(moved, 4., 0.);
    std::fs::write(&go, "").unwrap();
    // The first line scrolls out of the view while the button is down.
    window.see("line-99");
    let _ = std::fs::remove_file(&go);
    window.pointer(moved, 6., 0.);
    window.pointer(up, 6., 0.);
    window.command("c");
    let copied = window.clipboard.get_text().unwrap().unwrap();
    assert!(copied.starts_with("hello world\nline-0\n"), "{copied:?}");
}

#[test]
fn a_paste_the_terminal_cannot_take_is_left_out() {
    let mut window = Window::sh("stty -echo -icanon -icrnl; echo ready; exec cat -v");
    window.see("ready");
    let huge = "x".repeat(rusterm::terminal::INPUT_LIMIT + 1);
    window.clipboard.set_text(&huge).unwrap();
    window.command("v");
    window.type_text("after");
    let grid = window.see("after");
    assert!(!grid.text().contains('x'), "{}", grid.text());
}

#[test]
fn command_v_pastes_and_marks_it_when_the_program_asked() {
    let mut window =
        Window::sh("stty -echo -icanon; printf '\\033[?2004h'; echo ready; exec cat -v");
    window.see("ready");
    window.clipboard.set_text("one\ntwo").unwrap();
    window.command("v");
    window.see("^[[200~one");
    window.see("two^[[201~");
}

/// The program looks for a picture itself then (#301).
#[test]
fn command_v_without_a_text_sends_an_empty_paste() {
    for text in [None, Some("")] {
        let mut window =
            Window::sh("stty -echo -icanon; printf '\\033[?2004h'; echo ready; exec cat -v");
        window.see("ready");
        if let Some(text) = text {
            window.clipboard.set_text(text).unwrap();
        }
        window.command("v");
        window.type_text("after");
        window.see("^[[200~^[[201~after");
    }
}

#[test]
fn command_v_without_a_text_sends_nothing_without_bracketed_paste() {
    let mut window = Window::sh("stty -echo -icanon; echo ready; exec cat -v");
    window.see("ready");
    window.command("v");
    window.type_text("after");
    let grid = window.see("after");
    assert!(!grid.text().contains('^'), "{}", grid.text());
}

#[test]
fn the_wheel_scrolls_back_and_typing_returns() {
    let mut window =
        Window::sh("i=0; while [ $i -lt 200 ]; do echo line-$i; i=$((i+1)); done; read x");
    window.see("line-199");
    window.draw();
    let (x, y) = window.origin_of(0);
    let wheel = |delta| ScrollInput {
        position: (x + 40., y + 40.),
        delta: (0., delta),
        modifiers: Modifiers::default(),
    };
    window
        .runtime_mut()
        .dispatch_scroll_input(wheel(-4000.))
        .unwrap();
    let grid = window.see("line-0");
    assert!(
        grid.cursor_state().is_none(),
        "the cursor is below the view"
    );
    window.type_text("y");
    window.see("line-199");
}

#[test]
fn leaving_and_returning_keeps_the_program_and_its_keyboard() {
    let mut window = Window::sh("read line; echo \"got:$line\"; read x");
    window.runtime_mut().activate("new-session").unwrap();
    window.draw();
    assert!(window.runtime().dom().by_id("terminal-grid-0").is_none());
    window.runtime_mut().activate("session-0").unwrap();
    window.draw();
    window.draw();
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.type_text("back");
    window.enter();
    window.see("got:back");
}

#[test]
fn a_shell_that_cannot_start_is_reported_in_its_tab() {
    let window = Window::open(Err("no rush on PATH".to_owned()));
    let dom = window.runtime().dom();
    assert!(dom.by_id("terminal-grid-0").is_none());
    assert!(window.texts().contains("The shell did not start\n"));
    assert!(window.texts().contains("no rush on PATH\n"));

    let missing = SpawnOptions::new("/no/such/shell", "/");
    let window = Window::open(Ok(missing));
    let dom = window.runtime().dom();
    assert!(dom.by_id("terminal").is_some());
    assert!(window.texts().contains("/no/such/shell"));
}

#[test]
fn new_tabs_run_their_own_shells_and_the_close_button_ends_one() {
    let mut window = Window::tabs_with_undo_grace(
        &[
            "echo pid:$$; exec sleep 100",
            "echo pid:$$; read line; echo got:$line; exec sleep 100",
        ],
        Duration::ZERO,
    );
    window.wait("first pid", |w| w.grid_of(0).text().contains("pid:"));
    let first = pid_on(&window.grid_of(0));

    window.chord("t");
    assert_eq!(window.runtime().focused(), Some("terminal-input-1"));
    window.wait("second pid", |w| w.grid_of(1).text().contains("pid:"));
    let second = pid_on(&window.grid_of(1));
    window.type_text("two");
    window.enter();
    window.wait("echo", |w| w.grid_of(1).text().contains("got:two"));

    // Each tab keeps its own screen.
    window.press("session-0");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    assert!(!window.grid_of(0).text().contains("got:two"));
    window.press("session-1");
    assert!(window.grid_of(1).text().contains("got:two"));

    // Only the selected tab has a close button.
    assert!(!window.has("close-0"));
    window.press("session-0");
    window.press("close-0");
    assert!(!window.has("session-1"), "one tab is left");
    assert!(window.grid_of(1).text().contains("got:two"));
    wait_until_gone(&first);
    assert!(alive(&second));
}

#[test]
fn closing_the_last_tab_opens_a_new_shell_and_does_not_wait() {
    // This program ignores SIGHUP and gets a long hang-up grace period so that
    // any blocking close would wait for SIGKILL and reap it before returning,
    // regardless of how busy the machine is.
    let mut first = sh("trap '' HUP; echo \"pid:$$.\"; exec sleep 100");
    first.hangup_grace = PATIENCE;
    let second = sh("read line; echo \"got:$line\"; read x");
    let next = AtomicUsize::new(0);
    let mut window = Window::launching_with_undo_grace(
        move || {
            let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Launch {
                options: if nth == 1 { &first } else { &second }.clone(),
                fallback: false,
            })
        },
        Duration::ZERO,
    );
    window.wait("pid", |w| w.grid_of(0).text().contains("pid:"));
    let pid = pid_on(&window.grid_of(0));

    window.chord("w");
    assert!(window.has("terminal-grid-1"));
    assert!(window.has("session-0") && !window.has("session-1"));
    assert_eq!(window.runtime().focused(), Some("terminal-input-1"));
    assert!(
        alive(&pid),
        "closing waited for the old shell ({pid}) to end"
    );

    // The replacement shell is already interactive while the old one is still
    // in its hang-up grace period.
    window.type_text("ready");
    window.enter();
    window.wait("new shell", |w| w.grid_of(1).text().contains("got:ready"));
    assert!(
        alive(&pid),
        "old shell ({pid}) ended before its hang-up grace period"
    );

    let _ = std::process::Command::new("/bin/kill")
        .args(["-9", &pid])
        .status();
    wait_until_gone(&pid);
}

#[test]
fn a_click_on_the_close_button_closes_the_tab() {
    let mut window = Window::tabs(&["read line"]);
    window.chord("t");
    window.press("session-0");
    let id = window.runtime().dom().by_id("close-0").unwrap();
    let bounds = window.runtime().computed().expect("a layout").nodes[id.index()].bounds;
    let (x, y) = (bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.);
    window.runtime_mut().dispatch(down(x, y)).unwrap();
    window.runtime_mut().dispatch(up(x, y)).unwrap();
    window.draw();
    assert!(!window.has("session-1"));
    assert!(window.has("terminal-grid-1"), "the other tab is shown");
}

#[test]
fn output_of_a_tab_in_the_background_wakes_nobody() {
    let mut window = Window::tabs(&[
        "i=0; while :; do echo line-$i; i=$((i+1)); done",
        "read line",
    ]);
    window.see("line-");
    window.chord("t");
    // What was on the way arrives.
    window.settle(Duration::from_millis(200));
    window.assert_quiet(Duration::from_millis(500), "a hidden tab woke the window");

    // Its program went on, and its screen is current again.
    let last = |grid: CellGrid| -> u64 {
        let text = grid.text();
        let numbers = text.split("line-").skip(1).filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        });
        numbers.max().expect("a numbered line")
    };
    window.press("session-0");
    let first = last(window.grid_of(0));
    window.wait("new output", |w| last(w.grid_of(0)) > first);
}

#[test]
fn the_tab_is_named_after_the_folder_its_shell_is_in() {
    let scratch = Scratch::new("cd");
    let folder = scratch.folder("api 專案");
    let home = std::fs::canonicalize(std::env::var_os("HOME").expect("a home")).unwrap();
    let mut options = sh("read x; cd \"$TO\"; echo moved; read y; cd \"$BACK\"; echo home; read z");
    options.env.push(("TO".into(), folder.clone().into()));
    options.env.push(("BACK".into(), home.into()));
    let mut window = Window::open(Ok(options));
    // The shell started in "/".
    assert_eq!(window.name("session-0"), "/");

    window.enter();
    window.wait("new name", |w| w.name("session-0") == "api 專案");
    let path = folder.to_str().unwrap();
    assert!(window.texts().lines().any(|line| line == path), "{path}");

    window.enter();
    window.wait("home", |w| w.name("session-0") == "~");
    assert!(window.texts().lines().any(|line| line == "~"));
}

#[test]
fn a_folder_that_was_deleted_keeps_its_name() {
    let scratch = Scratch::new("deleted");
    let folder = scratch.folder("gone soon");
    let mut options = sh("cd \"$TO\"; echo in; read x; rmdir \"$TO\"; echo removed; read y");
    options.env.push(("TO".into(), folder.into()));
    let mut window = Window::open(Ok(options));
    window.wait("new name", |w| w.name("session-0") == "gone soon");
    window.enter();
    window.see("removed");
    // A later read, if there is one, has its time.
    window.settle(Duration::from_millis(300));
    assert_eq!(window.name("session-0"), "gone soon");
}

#[test]
fn a_tab_in_the_background_takes_its_new_name_once() {
    let scratch = Scratch::new("background");
    let folder = scratch.folder("behind");
    let gate = scratch.0.join("go");
    let flood = "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; cd \"$TO\"; \
                 while :; do echo flood; done";
    let mut first = sh(flood);
    first.env.push(("GATE".into(), gate.clone().into()));
    first.env.push(("TO".into(), folder.into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let mut window = Window::launching(move || {
        let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Launch {
            options: if nth == 1 { &first } else { &second }.clone(),
            fallback: false,
        })
    });
    window.chord("t");
    std::fs::write(&gate, "").unwrap();
    window.wait("new name", |w| w.name("session-0") == "behind");
    // The output goes on, but the name stays, so nothing wakes the window.
    window.assert_quiet(Duration::from_millis(500), "a hidden tab woke the window");
}

#[test]
fn an_exit_is_reported_and_start_again_runs_a_new_shell() {
    let mut window = Window::tabs(&["read line; exit 0", "read line; echo again; read x"]);
    window.enter();
    window.wait("exit notice", |w| w.has("shell-exit"));
    assert_eq!(window.name("shell-exit"), "The shell ended.");
    assert!(window.texts().contains("1 done"));
    window.type_text("nothing happens");
    window.enter();

    window.press("start-again");
    assert!(!window.has("shell-exit"));
    assert!(window.texts().contains("0 done"), "a new shell is idle");
    assert_eq!(window.runtime().focused(), Some("terminal-input-1"));
    window.enter();
    window.wait("new shell", |w| w.grid_of(1).text().contains("again"));
}

#[test]
fn a_code_or_a_signal_is_named() {
    for (script, message) in [
        ("exit 3", "The shell ended with code 3."),
        ("kill -TERM $$", "The shell ended by signal 15."),
    ] {
        let mut window = Window::sh(script);
        window.wait("exit notice", |w| w.has("shell-exit"));
        assert_eq!(window.name("shell-exit"), message);
    }
}

#[test]
fn a_hidden_tab_still_reports_its_exit() {
    let mut window = Window::tabs(&["echo hi; sleep 0.5; exit 0", "read line"]);
    window.see("hi");
    window.chord("t");
    window.wait("done", |w| w.texts().contains("1 done"));
    window.press("session-0");
    assert!(window.has("shell-exit"));
}

#[test]
fn a_fallback_shell_is_announced_in_its_tab() {
    let window = Window::launching(|| {
        Ok(Launch {
            options: sh("read line"),
            fallback: true,
        })
    });
    assert_eq!(
        window.name("shell-fallback"),
        "rush was not found in the app, at ~/.local/bin/rush or on PATH. This tab uses /bin/sh."
    );
}

#[test]
fn a_tab_takes_the_size_of_the_window_when_it_is_shown_again() {
    let mut window = Window::tabs(&["read line"]);
    let before = window.grid_of(0).columns();
    window.chord("t");
    assert_eq!(window.grid_of(1).columns(), before);
    window.draw_at(800., 600.);
    let narrow = window.grid_of(1).columns();
    assert!(narrow < before);
    window.runtime_mut().activate("session-0").unwrap();
    window.draw_at(800., 600.);
    assert_eq!(window.grid_of(0).columns(), narrow);
}

#[test]
fn a_dismissed_notice_stays_away_from_its_tab_only() {
    let mut window = Window::launching(|| {
        Ok(Launch {
            options: sh("exit 0"),
            fallback: true,
        })
    });
    window.wait("exit notice", |w| w.has("shell-exit"));
    window.press("shell-exit-dismiss");
    assert!(!window.has("shell-exit"));
    window.press("shell-fallback-dismiss");
    assert!(!window.has("shell-fallback"));
    window.chord("t");
    assert!(window.has("shell-fallback"), "a new tab says it again");
}

#[test]
fn typing_after_a_notice_is_closed_reaches_the_program() {
    let mut window = Window::launching(|| {
        Ok(Launch {
            options: sh("read line; echo \"got:$line\"; read line"),
            fallback: true,
        })
    });
    window.press("shell-fallback-dismiss");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.type_text("rusterm");
    window.enter();
    window.see("got:rusterm");
}

#[test]
fn closing_the_window_ends_stubborn_shells_together() {
    // Each shell ignores SIGHUP, so each takes the half second until SIGKILL.
    let mut window = Window::tabs(&["trap '' HUP; echo \"pid:$$.\"; while :; do sleep 1; done"]);
    let mut pids = Vec::new();
    for tab in 0..4 {
        if tab > 0 {
            window.chord("t");
        }
        window.wait("pid", |w| w.grid_of(tab).text().contains("pid:"));
        pids.push(pid_on(&window.grid_of(tab)));
    }
    let start = Instant::now();
    drop(window);
    let took = start.elapsed();
    // One after the other would be two seconds.
    assert!(took < Duration::from_millis(1500), "it took {took:?}");
    for pid in pids {
        assert!(!alive(&pid), "shell {pid} is still there");
    }
}

#[test]
fn the_failed_screen_can_try_again_and_close_the_tab() {
    let tries = AtomicUsize::new(0);
    let mut window = Window::launching(move || match tries.fetch_add(1, Ordering::Relaxed) + 1 {
        1 => Err("not yet".to_owned()),
        _ => Ok(Launch {
            options: sh("echo up; read line"),
            fallback: false,
        }),
    });
    window.press("try-again");
    assert!(!window.has("try-again"));
    window.wait("shell", |w| w.has("terminal-grid-1"));
    window.wait("output", |w| w.grid_of(1).text().contains("up"));

    let mut window = Window::open(Err("never".to_owned()));
    window.press("failed-close");
    assert!(window.has("session-0") && !window.has("session-1"));
    assert!(window.has("try-again"), "the last tab is replaced");
}

#[test]
fn start_again_names_the_tab_after_the_folder_the_new_shell_starts_in() {
    let scratch = Scratch::new("again");
    let start = scratch.folder("start 起點");
    let elsewhere = scratch.folder("elsewhere");
    let mut first = sh("read x; cd \"$TO\"; echo moved; read y; exit 0");
    first.env.push(("TO".into(), elsewhere.into()));
    first.cwd.clone_from(&start);
    let mut second = sh("read line");
    second.cwd.clone_from(&start);
    let next = AtomicUsize::new(0);
    let mut window = Window::launching(move || {
        let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Launch {
            options: if nth == 1 { &first } else { &second }.clone(),
            fallback: false,
        })
    });
    window.enter();
    window.wait("new name", |w| w.name("session-0") == "elsewhere");
    window.enter();
    window.wait("exit notice", |w| w.has("shell-exit"));

    // No wake is taken: the name is there with the press itself.
    window.press("start-again");
    assert_eq!(window.name("session-0"), "start 起點");
    let path = start.to_str().unwrap();
    assert!(window.texts().lines().any(|line| line == path), "{path}");
}

#[test]
fn the_window_keys_do_not_reach_the_program_and_keep_the_terminal_focused() {
    // The first bytes each program gets are shown in hexadecimal.
    let reads = "stty -echo -icanon; echo ready; head -c 1 | od -An -tx1; echo end; read x";
    let mut window = Window::tabs(&[reads, reads]);
    window.see("ready");
    window.chord("t");
    window.wait("second tab", |w| w.grid_of(1).text().contains("ready"));

    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    for (key, focused) in [
        (Key::ArrowLeft, "terminal-input-0"),
        (Key::ArrowRight, "terminal-input-1"),
        (Key::ArrowUp, "terminal-input-1"),
        (Key::ArrowDown, "terminal-input-1"),
        (Key::Character("1".into()), "terminal-input-1"),
        (Key::Character("9".into()), "terminal-input-1"),
    ] {
        assert_eq!(
            window.key(key.clone(), command),
            Routed::Shortcut,
            "{key:?}"
        );
        window.draw();
        window.draw();
        assert_eq!(window.runtime().focused(), Some(focused), "{key:?}");
    }

    // From the filter: a switch gives the keyboard to the terminal.
    window.press("workspace-filter");
    assert_eq!(
        window.key(Key::Character("5".into()), command),
        Routed::Shortcut
    );
    window.draw();
    assert_eq!(
        window.runtime().focused(),
        Some("workspace-filter"),
        "there is no fifth workspace"
    );
    assert_eq!(window.key(Key::ArrowLeft, command), Routed::Shortcut);
    window.draw();
    window.draw();
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    // None of those keys reached a program: the first byte is the z.
    for (session, id) in [(0, "session-0"), (1, "session-1")] {
        window.press(id);
        window.type_text("z");
        window.wait("the dump", |w| w.grid_of(session).text().contains("end"));
        let screen = window.grid_of(session).text();
        let dump = screen.split("ready").nth(1).unwrap().split("end").next();
        assert_eq!(dump.unwrap().trim(), "7a", "tab {session}");
    }
}

#[test]
fn typing_reaches_the_shell_after_the_window_was_away() {
    let mut window = Window::sh("read line; echo \"got:$line\"; read x");
    window.runtime_mut().window_deactivated().unwrap();
    window.draw();
    assert_eq!(window.runtime().focused(), None);
    window.runtime_mut().window_activated().unwrap();
    window.draw();
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.caret();
    window.type_text("back");
    window.enter();
    window.see("got:back");
}

#[test]
fn struck_text_reaches_the_grid_with_its_flag() {
    let mut window = Window::sh("printf '\\033[9mgone\\033[0m kept'; read x");
    let grid = window.see("kept");
    let struck = |column| {
        let cell: &surface::Cell = &grid.row(0)[column];
        cell.flags.contains(surface::CellFlags::STRIKETHROUGH)
    };
    assert!(struck(0) && struck(3));
    assert!(!struck(5));
}

#[test]
fn italic_text_reaches_the_grid_with_its_flag_and_ligatures_disabled() {
    let mut window = Window::sh("printf '\\033[3mslanted\\033[0m plain'; read x");
    let grid = window.see("plain");
    let italic = |column| {
        let cell: &surface::Cell = &grid.row(0)[column];
        cell.flags.contains(surface::CellFlags::ITALIC)
    };
    assert!(italic(0) && italic(6));
    assert!(!italic(8));
    assert!(!grid.ligatures_enabled());
}

#[test]
fn double_click_and_triple_click_select_word_and_line_through_harness() {
    let mut window = Window::sh("printf 'alpha beta_two gamma\\nsecond line here\\n'; read x");
    window.see("second line here");
    let none = Modifiers::default();

    // Double-click inside `beta_two` (row 0, col 8) selects the whole word.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        8.,
        0.,
        none,
        2,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        8.,
        0.,
        none,
        0,
    );
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("beta_two".into())));

    // Triple-click on row 1 selects the entire logical line.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        3.,
        1.,
        none,
        3,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        3.,
        1.,
        none,
        0,
    );
    window.command("c");
    assert_eq!(
        window.clipboard.get_text(),
        Ok(Some("second line here".into()))
    );
}

#[test]
fn raw_pointer_sgr_mouse_and_cmd_click_through_harness() {
    let mut window = Window::sh(
        "stty -echo -icanon; printf '\\033[?1002h\\033[?1006h  ! echo ok\\nREADY\\n'; exec cat -v",
    );
    window.see("READY");
    let none = Modifiers::default();

    // Immediate 0px-slop Primary Down/Up + Middle + Secondary in SGR mouse mode.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        2.,
        1.,
        none,
        1,
    );
    window.see("^[[<0;3;2M");
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        2.,
        1.,
        none,
        0,
    );
    window.see("^[[<0;3;2m");

    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Middle),
        1.,
        1.,
        none,
        1,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Middle),
        1.,
        1.,
        none,
        0,
    );
    window.see("^[[<1;2;2M^[[<1;2;2m");

    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Secondary),
        0.,
        1.,
        none,
        1,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Secondary),
        0.,
        1.,
        none,
        0,
    );
    window.see("^[[<2;1;2M^[[<2;1;2m");

    // Shift+Drag bypasses TUI mouse reporting and selects locally.
    let shift = Modifiers {
        shift: true,
        ..none
    };
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        0.,
        1.,
        shift,
        1,
    );
    window.pointer_raw(
        PointerPhase::Move,
        Some(PointerButton::Primary),
        4.,
        1.,
        shift,
        0,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        4.,
        1.,
        shift,
        0,
    );
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("READY".into())));

    // Direct Modifiers.meta ⌘+Click on `! echo ok` (row 0) injects the command.
    let meta = Modifiers { meta: true, ..none };
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        6.,
        0.,
        meta,
        1,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        6.,
        0.,
        meta,
        0,
    );
    window.see("echo ok");
}

/// The shell command that sends one report of OSC 7501.
fn report(body: &str) -> String {
    format!("printf '\\033]7501;{body}\\033\\\\'")
}

#[test]
fn a_report_marks_and_names_the_tab() {
    let working = report("state=working:app=claude-code");
    let blocked = report("state=blocked:app=claude-code:kind=permission");
    let clear = report("state=clear");
    let mut window = Window::sh(&format!(
        "{working}; read a; {blocked}; read b; {clear}; read c"
    ));
    window.inspect();
    window.wait("running", |w| w.texts().contains("1 running"));
    assert!(window.texts().lines().any(|line| line == "claude"));
    window.enter();
    window.wait("waiting", |w| w.texts().contains("1 waiting"));
    window.enter();
    window.wait("shell", |w| w.texts().lines().any(|line| line == "shell"));
    assert!(window.texts().contains("0 waiting"));
    assert!(window.texts().contains("0 running"));
}

#[test]
fn command_j_finds_a_tab_that_reported_while_it_was_hidden() {
    let scratch = Scratch::new("waiting");
    let gate = scratch.0.join("go");
    let ask = report("state=error:app=claude-code");
    let mut first = sh(&format!(
        "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; {ask}; read x"
    ));
    first.env.push(("GATE".into(), gate.clone().into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let mut window = Window::launching(move || {
        let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Launch {
            options: if nth == 1 { &first } else { &second }.clone(),
            fallback: false,
        })
    });
    window.chord("t");
    std::fs::write(&gate, "").unwrap();
    window.wait("failed", |w| w.texts().contains("1 failed"));
    window.chord("j");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
}

#[test]
fn a_report_that_is_repeated_in_a_hidden_tab_wakes_once() {
    let scratch = Scratch::new("repeated");
    let gate = scratch.0.join("go");
    let working = report("state=working");
    let mut first = sh(&format!(
        "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; while :; do {working}; done"
    ));
    first.env.push(("GATE".into(), gate.clone().into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let mut window = Window::launching(move || {
        let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Launch {
            options: if nth == 1 { &first } else { &second }.clone(),
            fallback: false,
        })
    });
    window.chord("t");
    std::fs::write(&gate, "").unwrap();
    window.wait("running", |w| w.texts().contains("1 running"));
    window.settle(Duration::from_millis(200));
    window.assert_quiet(
        Duration::from_millis(500),
        "the same report woke the window",
    );
}

#[test]
fn done_stays_until_a_key_goes_to_the_terminal() {
    let done = report("state=done:app=claude-code");
    let mut window = Window::tabs(&[&format!("stty -echo; {done}; read a; read b"), "read line"]);
    window.inspect();
    window.wait("done", |w| w.texts().contains("1 done"));
    window.chord("t");
    window.press("session-0");
    window.settle(Duration::from_millis(200));
    assert!(window.texts().contains("1 done"), "selecting is not seeing");
    window.type_text("a");
    window.wait("seen", |w| w.texts().contains("0 done"));
    assert!(window.texts().lines().any(|line| line == "claude"));
}

#[test]
fn a_program_that_is_gone_leaves_no_running_tab() {
    let working = report("state=working:app=claude-code");
    // With job control the inner shell is a job of its own, as claude is in
    // an interactive shell.
    let mut window = Window::sh(&format!(
        "set -m; /bin/sh -c \"{}; read x\"; echo back; read y",
        working.replace('\\', "\\\\")
    ));
    window.inspect();
    window.wait("running", |w| w.texts().contains("1 running"));
    window.enter();
    window.wait("shell", |w| w.texts().contains("0 running"));
    assert!(window.texts().lines().any(|line| line == "shell"));
}

#[test]
fn enter_and_a_paste_see_a_result_too() {
    let failed = report("state=error:app=claude-code");
    let done = report("state=done:app=claude-code");
    let mut window = Window::sh(&format!(
        "stty -echo; {failed}; read a; {done}; read b; read c"
    ));
    window.wait("failed", |w| w.texts().contains("1 failed"));
    window.enter();
    window.wait("done", |w| w.texts().contains("1 done"));
    assert!(!window.texts().contains("1 failed"));
    window.clipboard.set_text("pasted").unwrap();
    window.command("v");
    window.wait("seen", |w| w.texts().contains("0 done"));
}

#[test]
fn another_program_than_claude_is_named_shell() {
    let working = report("state=working:app=brew");
    let mut window = Window::sh(&format!("{working}; read x"));
    window.inspect();
    window.wait("running", |w| w.texts().contains("1 running"));
    assert!(window.texts().lines().any(|line| line == "shell"));
    assert!(!window.texts().lines().any(|line| line == "claude"));
}

#[test]
fn a_hidden_tab_that_changes_all_the_time_wakes_at_a_limited_rate() {
    let scratch = Scratch::new("flapping");
    let gate = scratch.0.join("go");
    let working = report("state=working");
    let blocked = report("state=blocked");
    let mut first = sh(&format!(
        "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; while :; do {working}; {blocked}; done"
    ));
    first.env.push(("GATE".into(), gate.clone().into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let mut window = Window::launching(move || {
        let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Launch {
            options: if nth == 1 { &first } else { &second }.clone(),
            fallback: false,
        })
    });
    window.chord("t");
    std::fs::write(&gate, "").unwrap();
    // The program goes on changing its status for as long as this counts.
    let span = Duration::from_secs(1);
    let wakes = window.wakes_within(span);
    // One each tenth of a second, and one more at each end.
    assert!((1..=12).contains(&wakes), "{wakes} wakes in {span:?}");
}

#[test]
fn claude_code_plain_drag_selects_double_click_words_and_single_click_reports_sgr() {
    let claude = report("state=blocked:app=claude-code");
    let mut window = Window::sh(&format!(
        "stty -echo -icanon; {claude}; \
         printf '\\033[?1002h\\033[?1006hhello beta_two world\\nREADY\\n'; \
         exec cat -v"
    ));
    window.inspect();
    window.see("READY");
    window.wait("claude app status", |w| {
        w.texts().lines().any(|line| line == "claude")
    });
    let none = Modifiers::default();

    // 1. Plain left-drag (no Option/Shift) selects text and ⌘C copies it.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        0.,
        0.,
        none,
        1,
    );
    window.pointer_raw(
        PointerPhase::Move,
        Some(PointerButton::Primary),
        4.,
        0.,
        none,
        0,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        4.,
        0.,
        none,
        0,
    );
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("hello".into())));
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    // 2. Double-click selects a word even with ?1002h + ?1006h enabled.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        8.,
        0.,
        none,
        2,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        8.,
        0.,
        none,
        0,
    );
    window.command("c");
    assert_eq!(window.clipboard.get_text(), Ok(Some("beta_two".into())));

    // 3. Plain single click without drag still sends SGR Press + Release to the PTY.
    window.pointer_raw(
        PointerPhase::Down,
        Some(PointerButton::Primary),
        2.,
        1.,
        none,
        1,
    );
    window.pointer_raw(
        PointerPhase::Up,
        Some(PointerButton::Primary),
        2.,
        1.,
        none,
        0,
    );
    window.see("^[[<0;3;2M^[[<0;3;2m");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
}

#[test]
fn keys_on_terminal_screen_refocus_terminal_input_and_forward_to_pty() {
    let mut window = Window::sh("stty -echo -icanon; echo KREADY; exec cat -v");
    window.see("KREADY");

    // Force focus onto terminal-screen-0 instead of terminal-input-0.
    window.press("terminal-screen-0");
    assert_eq!(window.runtime().focused(), Some("terminal-screen-0"));

    // Pressing a terminal key immediately re-focuses terminal-input-0 and forwards it.
    assert_eq!(
        window.key(Key::ArrowUp, Modifiers::default()),
        Routed::Handler
    );
    window.draw();
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.see("^[[A");

    // Same for a plain character key if focus lands on terminal-screen-0 again.
    window.press("terminal-screen-0");
    assert_eq!(window.runtime().focused(), Some("terminal-screen-0"));
    assert_eq!(
        window.key(Key::Character("q".into()), Modifiers::default()),
        Routed::Handler
    );
    window.draw();
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.see("q");
}

fn button_center(window: &Window, key: &str) -> (f32, f32) {
    let runtime = window.runtime();
    let node = runtime.dom().by_id(key).unwrap();
    let b = runtime.computed().unwrap().nodes[node.index()].bounds;
    (b.x + b.width / 2., b.y + b.height / 2.)
}

fn button_pointer(window: &mut Window, position: (f32, f32), phase: PointerPhase) {
    window
        .runtime_mut()
        .dispatch_pointer_input(surface_app::PointerInput {
            phase,
            button: (phase != PointerPhase::Move).then_some(PointerButton::Primary),
            position,
            bounds: surface::Rect::default(),
            modifiers: Modifiers::default(),
            click_count: u8::from(phase == PointerPhase::Down),
        })
        .unwrap();
    window.draw();
}

#[test]
fn adjacent_command_buttons_stay_inside_their_own_terminal_rows() {
    let mut window = Window::tabs_with_undo_grace(
        &["stty -echo; printf '  ! echo first\\n  ! echo second\\n\\nREADY\\n'; read x"],
        Duration::ZERO,
    );
    window.see("READY");
    for zoom in ["0", "-", "-", "-", "-", "0", "=", "="] {
        window.chord(zoom);
        let grid = window.grid();
        let height = grid.row_height();
        let (_, top) = window.origin_of(0);
        let runtime = window.runtime();
        let dom = runtime.dom();
        let layout = runtime.computed().unwrap();
        for row in 0..2 {
            let start = top + row as f32 * height;
            let end = start + height;
            for action in ["overlay", "run", "tty", "copy"] {
                let key = format!("bang-{action}-0-{row}");
                let id = dom.by_id(&key).unwrap();
                let bounds = layout.nodes[id.index()].bounds;
                assert!(
                    bounds.y >= start && bounds.y + bounds.height <= end,
                    "{key} {bounds:?} crosses its row ({start}..{end}), font {}",
                    grid.size()
                );
                if action != "overlay" {
                    let x = bounds.x + bounds.width * 0.5;
                    assert_eq!(layout.hit_test(dom, x, (start + end) * 0.5), Some(id));
                    for y in [start - 0.25, end + 0.25] {
                        assert_ne!(layout.hit_test(dom, x, y), Some(id), "{key} at {y}");
                    }
                }
            }
        }
    }
}

#[test]
fn command_actions_highlight_only_the_hovered_command_and_its_wrapped_rows() {
    use surface::{ExtendedPaintOp, PaintOp};
    use surface_app::Event;

    let mut window = Window::tabs_with_undo_grace(
        &[concat!(
            "stty -echo; printf '\\033[38;2;181;191;255m! echo first\\n! echo second --mode preview\\033[0m\\n",
            "- 在 Web 查看畫面\\n\\n  ! echo third\\n    --option value\\n\\nREADY\\n'; read x",
        )],
        Duration::ZERO,
    );
    window.see("READY");
    let grid = window.grid();
    let height = grid.row_height();
    let (left, top) = window.origin_of(0);
    let highlights = |window: &mut Window| {
        let frame = window
            .runtime_mut()
            .render_extended(1000., 600., &mut Metrics)
            .unwrap();
        frame
            .ops()
            .iter()
            .filter_map(|op| {
                let ExtendedPaintOp::Legacy(PaintOp::Quad {
                    rect, clip, color, ..
                }) = op
                else {
                    return None;
                };
                let visible = rect.intersect(*clip);
                (visible.x <= left + 1.
                    && visible.width > 300.
                    && visible.y >= top
                    && visible.y < top + 6. * height
                    && color.3 > 0
                    && color.3 <= 25)
                    .then_some(visible)
            })
            .collect::<Vec<_>>()
    };
    assert!(highlights(&mut window).is_empty());
    for (key, start_row, rows) in [
        ("bang-run-0-0", 0, 1),
        ("bang-copy-0-0", 0, 1),
        ("bang-run-0-1", 1, 1),
        ("bang-copy-0-1", 1, 1),
        ("bang-run-0-2", 4, 2),
        ("bang-copy-0-2", 4, 2),
    ] {
        let point = button_center(&window, key);
        button_pointer(&mut window, point, PointerPhase::Move);
        let marks = highlights(&mut window);
        assert_eq!(marks.len(), 1, "{key} {marks:?}");
        assert_eq!(marks[0].y, top + start_row as f32 * height);
        assert_eq!(marks[0].height, rows as f32 * height);
        let runtime = window.runtime();
        let dom = runtime.dom();
        assert_eq!(
            runtime
                .computed()
                .unwrap()
                .hit_test(dom, left + 50., marks[0].y),
            dom.by_id("terminal-screen-0")
        );
        assert!(window.grid().shares_cells(&grid));
        assert_eq!(runtime.focused(), Some("terminal-input-0"));
    }
    window
        .runtime_mut()
        .dispatch(Event::PointerMove {
            x: left + 50.,
            y: top + 4.5 * height,
        })
        .unwrap();
    assert!(
        highlights(&mut window).is_empty(),
        "text itself is not a button"
    );
    let point = button_center(&window, "bang-run-0-1");
    button_pointer(&mut window, point, PointerPhase::Move);
    assert_eq!(highlights(&mut window).len(), 1);
    window.runtime_mut().dispatch(Event::PointerLeave).unwrap();
    assert!(highlights(&mut window).is_empty());
    assert_eq!(window.clipboard.get_text(), Ok(None));
}

#[test]
fn command_actions_cancel_a_held_click_if_the_command_changes() {
    // The new command reuses the same row and overlay index. Only a fresh
    // click on it should copy or send it, even while terminal output streams.
    for action in ["tty", "run", "copy"] {
        let mut window = Window::tabs_with_undo_grace(
            &[concat!(
                "stty -echo; printf '  ! echo first\\n\\nREADY\\n'; read x; ",
                "printf '\\033[H\\033[K  ! echo other\\n\\nCHANGED\\n'; ",
                "IFS= read -r cmd; printf 'input=<%s>\\n' \"$cmd\"; ",
                "read x; echo UPDATED; IFS= read -r cmd; printf 'fresh=<%s>\\n' \"$cmd\"; read end",
            )],
            Duration::ZERO,
        );
        window.see("READY");
        let key = format!("bang-{action}-0-0");
        let point = button_center(&window, &key);
        button_pointer(&mut window, point, PointerPhase::Down);
        assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
        window.enter();
        window.see("CHANGED");
        assert!(window.has(&key));
        button_pointer(&mut window, point, PointerPhase::Up);
        assert_eq!(window.clipboard.get_text(), Ok(None));
        window.type_text("marker");
        window.enter();
        let grid = window.see("input=<");
        assert!(grid.text().contains("input=<marker>"), "{}", grid.text());
        button_pointer(&mut window, point, PointerPhase::Down);
        // Unrelated PTY output during a second press does not cancel it.
        window.enter();
        window.see("UPDATED");
        button_pointer(&mut window, point, PointerPhase::Up);
        if action == "copy" {
            assert_eq!(window.clipboard.get_text(), Ok(Some("echo other".into())));
        } else if action == "tty" {
            window.see("fresh=<rusterm tty -- /bin/sh -c 'echo other'>");
        } else {
            window.see("fresh=<echo other>");
        }
    }
}

#[test]
fn run_and_copy_use_only_the_suggestion_before_the_next_bullet() {
    // Capture the bytes sent by Run as data, without executing them.
    let mut window = Window::sh(concat!(
        "stty -echo; printf '  ! echo first\\n  ! echo second --mode preview\\n",
        "  - 其他事項在下方\\n\\nREADY\\n'; ",
        "IFS= read -r cmd; printf 'received=<%s>\\n' \"$cmd\"; ",
        "IFS= read -r cmd; printf 'clicked=<%s>\\n' \"$cmd\"; read end",
    ));
    window.see("READY");
    window.press("bang-copy-0-1");
    assert_eq!(
        window.clipboard.get_text(),
        Ok(Some("echo second --mode preview".into()))
    );
    window.press("bang-run-0-1");
    window.see("received=<echo second --mode preview>");
    let meta = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    for (phase, count) in [(PointerPhase::Down, 1), (PointerPhase::Up, 0)] {
        window.pointer_raw(phase, Some(PointerButton::Primary), 6., 1., meta, count);
    }
    window.enter();
    window.see("clicked=<echo second --mode preview>");
}

#[test]
fn second_command_buttons_exclude_the_following_chinese_web_bullet() {
    // Claude Code paints adjacent suggestions in the accent color and returns
    // to normal text for the next list item, without leaving a blank line.
    // Read what Run actually sends. Never execute the captured text.
    let mut window = Window::tabs_with_undo_grace(
        &[concat!(
            "stty -echo; printf '\\033[38;2;181;191;255m! echo first\\n",
            "! echo demo_01234567-89ab-cdef-0123-456789abcdef --action preview\\033[0m\\n",
            "- 在 Web 查看畫面，這些說明不屬於指令。\\n\\nREADY\\n'; ",
            "IFS= read -r cmd; printf 'received=<%s>\\n' \"$cmd\"; read end",
        )],
        Duration::ZERO,
    );
    window.see("READY");
    let expected = "echo demo_01234567-89ab-cdef-0123-456789abcdef --action preview";
    for key in ["bang-copy-0-1", "bang-run-0-1"] {
        let point = button_center(&window, key);
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            button_pointer(&mut window, point, phase);
        }
        assert_eq!(
            window.clipboard.get_text().unwrap().as_deref(),
            Some(expected)
        );
    }
    let grid = window.see("received=<");
    let received = format!("received=<{expected}>");
    assert!(
        grid.text().lines().any(|line| line.trim() == received),
        "{}",
        grid.text()
    );
}

#[test]
fn floating_bang_actions_follow_suggestions_and_disappear_on_submission() {
    // Write terminal output only. The same command is first suggested, then
    // redrawn as submitted input, followed by a separate queued command.
    let mut window = Window::sh(concat!(
        "stty -echo; printf '  ! echo demo\\n\\nFIRST\\n'; read x; ",
        "printf '\\033[2J\\033[H\\033[48;2;65;60;65m\\033[35m! \\033[37mecho demo\\033[K\\033[0m\\n\\n",
        "! echo pending\\n  ⎿  Queued · ctrl+enter to send now\\n\\nSECOND\\n'; read x; ",
        "printf '\\n  ! echo next\\n\\nTHIRD\\n'; read x",
    ));
    window.see("FIRST");
    assert!(window.has("bang-run-0-0"));
    assert!(window.has("bang-copy-0-0"));
    window.enter();
    let grid = window.see("SECOND");
    assert!(grid.text().contains("! echo demo"));
    assert!(grid.text().contains("Queued"));
    assert!(!window.has("bang-overlay-0-0"));
    assert!(!window.has("bang-run-0-0"));
    assert!(!window.has("bang-copy-0-0"));
    window.enter();
    window.see("THIRD");
    assert!(window.has("bang-run-0-0"));
    assert!(!window.has("bang-overlay-0-1"));
    window.press("bang-copy-0-0");
    assert_eq!(window.clipboard.get_text(), Ok(Some("echo next".into())));
}

#[test]
fn terminal_button_does_not_wrap_an_existing_rusterm_tty_command() {
    let mut window = Window::sh(
        r#"printf '%s\n' '  ! rusterm tty -- tool login' READY
           IFS= read -r line
           printf 'GOT[%s]\n' "$line"
           read x"#,
    );
    window.see("READY");
    window.draw();
    window.press("bang-tty-0-0");
    let grid = window.see("GOT[");
    assert!(
        grid.text().contains("GOT[rusterm tty -- tool login]"),
        "{}",
        grid.text()
    );
}

#[test]
fn terminal_button_sends_the_exact_bang_command_as_one_shell_argument() {
    let mut window = Window::sh(
        r#"printf '%s\n' "  ! printf '%s' 'two words' && echo done" READY
           IFS= read -r line
           printf 'GOT[%s]\n' "$line"
           read x"#,
    );
    window.see("READY");
    window.draw();
    assert!(window.has("bang-tty-0-0"));
    window.press("bang-tty-0-0");
    window.see(r#"GOT[rusterm tty -- /bin/sh -c 'printf "#);
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
}

#[test]
fn floating_bang_overlay_copies_and_runs_visible_command_while_keeping_focus() {
    let mut window = Window::sh(
        "printf '  ! echo bang_overlay_ok\\nREADY\\n'; read cmd; sh -c \"$cmd\"; read x",
    );
    window.see("READY");
    window.draw();

    assert!(window.has("bang-run-0-0"));
    assert!(window.has("bang-copy-0-0"));

    // Real pointer click on Copy button via surface-platform's exact
    // dispatch_pointer_input pipeline: raw pointer capture on terminal-screen-0
    // must NOT intercept clicks over the floating overlay pill.
    let copy_center = {
        let id = window.runtime().dom().by_id("bang-copy-0-0").unwrap();
        let bounds = window.runtime().computed().expect("layout").nodes[id.index()].bounds;
        (bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.)
    };
    let copy_down = surface_app::PointerInput {
        phase: PointerPhase::Down,
        button: Some(PointerButton::Primary),
        position: copy_center,
        bounds: surface::Rect::default(),
        modifiers: Modifiers::default(),
        click_count: 1,
    };
    let copy_up = surface_app::PointerInput {
        phase: PointerPhase::Up,
        button: Some(PointerButton::Primary),
        position: copy_center,
        bounds: surface::Rect::default(),
        modifiers: Modifiers::default(),
        click_count: 0,
    };
    assert!(
        !window.runtime_mut().try_pointer_input(copy_down).unwrap(),
        "terminal-screen must not steal raw pointer input from bang-copy-0-0"
    );
    window
        .runtime_mut()
        .dispatch_pointer_input(copy_down)
        .unwrap();
    window
        .runtime_mut()
        .dispatch_pointer_input(copy_up)
        .unwrap();
    window.draw();
    window.draw();

    assert_eq!(
        window.clipboard.get_text(),
        Ok(Some("echo bang_overlay_ok".into()))
    );
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));

    // Real pointer click on Run button executes `echo bang_overlay_ok` in the shell.
    let run_center = {
        let id = window.runtime().dom().by_id("bang-run-0-0").unwrap();
        let bounds = window.runtime().computed().expect("layout").nodes[id.index()].bounds;
        (bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.)
    };
    let run_down = surface_app::PointerInput {
        phase: PointerPhase::Down,
        button: Some(PointerButton::Primary),
        position: run_center,
        bounds: surface::Rect::default(),
        modifiers: Modifiers::default(),
        click_count: 1,
    };
    let run_up = surface_app::PointerInput {
        phase: PointerPhase::Up,
        button: Some(PointerButton::Primary),
        position: run_center,
        bounds: surface::Rect::default(),
        modifiers: Modifiers::default(),
        click_count: 0,
    };
    assert!(
        !window.runtime_mut().try_pointer_input(run_down).unwrap(),
        "terminal-screen must not steal raw pointer input from bang-run-0-0"
    );
    window
        .runtime_mut()
        .dispatch_pointer_input(run_down)
        .unwrap();
    window.runtime_mut().dispatch_pointer_input(run_up).unwrap();
    window.draw();
    window.draw();

    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.see("bang_overlay_ok");
    window.until("executed bang_overlay_ok output line", |grid| {
        grid.text()
            .lines()
            .any(|line| line.trim() == "bang_overlay_ok")
    });
}

#[test]
fn shift_enter_uses_csi_u_when_enabled_and_option_sends_meta() {
    let mut window = Window::sh("stty -echo -icanon -icrnl; echo ready; exec cat -v");
    window.see("ready");
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let alt = Modifiers {
        alt: true,
        ..Modifiers::default()
    };

    // With CSI u disabled, Shift+Enter stays CR and Option sends ESC-prefixed Meta.
    assert_eq!(window.key(Key::Enter, shift), Routed::Handler);
    assert_eq!(window.key(Key::Character("p".into()), alt), Routed::Handler);
    assert_eq!(window.key(Key::Character("j".into()), alt), Routed::Handler);
    assert_eq!(window.key(Key::Enter, alt), Routed::Handler);
    window.type_text("|");
    window.see("^M^[p^[j^[^M|");

    // Enable CSI u disambiguation from the program.
    let mut window =
        Window::sh("stty -echo -icanon -icrnl; printf '\\033[>1u'; echo ready; exec cat -v");
    window.see("ready");
    assert_eq!(window.key(Key::Enter, shift), Routed::Handler);
    assert_eq!(
        window.key(Key::Enter, Modifiers::default()),
        Routed::Handler
    );
    assert_eq!(window.key(Key::Enter, alt), Routed::Handler);
    assert_eq!(window.key(Key::Character("p".into()), alt), Routed::Handler);
    window.type_text("|");
    window.see("^[[13;2u^M^[[13;3u^[[112;3u|");
}

#[test]
fn codex_and_agy_reports_have_full_parity_with_claude() {
    for (app, label) in [
        ("claude-code", "claude"),
        ("codex", "codex"),
        ("agy", "agy"),
    ] {
        // 1. All 5 states, record urgency ordering, key-press reset of done/error,
        //    and OSC 133;A prompt cleanup.
        let idle = report(&format!("state=idle:app={app}"));
        let working = report(&format!("id=a:state=working:app={app}"));
        let blocked = report(&format!("id=b:state=blocked:app={app}:kind=permission"));
        let clear_b = report("id=b:state=clear");
        let done = report(&format!("state=done:app={app}"));
        let failed = report(&format!("state=error:app={app}"));
        let prompt = "printf '\\033]133;A\\033\\\\'";

        let mut window = Window::sh(&format!(
            "stty -echo; {idle}; echo s1; read x; \
             {working}; read x; \
             {blocked}; read x; \
             {clear_b}; read x; \
             {done}; read x; \
             {failed}; read x; \
             {working}; read x; \
             {prompt}; read x"
        ));
        window.inspect();
        window.see("s1");
        window.wait(label, |w| w.texts().lines().any(|line| line == label));
        assert!(window.texts().contains("0 running"));
        assert!(window.texts().contains("0 waiting"));
        assert!(window.texts().contains("0 done"));

        // working -> 1 running
        window.enter();
        window.wait("working", |w| w.texts().contains("1 running"));
        assert!(window.texts().lines().any(|line| line == label));

        // blocked (more urgent than working) -> 1 waiting
        window.enter();
        window.wait("blocked", |w| w.texts().contains("1 waiting"));

        // clearing blocked falls back to working -> 1 running
        window.enter();
        window.wait("back to working", |w| {
            w.texts().contains("1 running") && w.texts().contains("0 waiting")
        });

        // done -> 1 done, then key press acknowledges done while keeping label
        window.enter();
        window.wait("done", |w| w.texts().contains("1 done"));
        assert!(window.texts().lines().any(|line| line == label));

        // error -> 1 failed (distinct from waiting), then key press acknowledges error
        window.enter();
        window.wait("error", |w| {
            w.texts().contains("1 failed") && w.texts().contains("0 done")
        });

        // working again, then OSC 133;A prompt cleans up back to shell
        window.enter();
        window.wait("working again", |w| {
            w.texts().contains("1 running") && !w.texts().contains("1 failed")
        });
        window.enter();
        window.wait("prompt cleanup", |w| {
            w.texts().contains("0 running") && w.texts().lines().any(|line| line == "shell")
        });

        // 2. Foreground job exit cleans up working status back to shell.
        let job_working = report(&format!("state=working:app={app}"));
        let mut window = Window::sh(&format!(
            "set -m; /bin/sh -c \"{}; read x\"; echo back; read y",
            job_working.replace('\\', "\\\\")
        ));
        window.inspect();
        window.wait("job running", |w| w.texts().contains("1 running"));
        assert!(window.texts().lines().any(|line| line == label));
        window.enter();
        window.wait("job gone", |w| {
            w.texts().contains("0 running") && w.texts().lines().any(|line| line == "shell")
        });
    }
}

#[test]
fn command_j_finds_waiting_codex_and_agy_tabs() {
    let codex_blocked = report("state=blocked:app=codex:kind=permission");
    let agy_error = report("state=error:app=agy");
    let mut window = Window::tabs(&[
        &format!("{codex_blocked}; read x"),
        &format!("{agy_error}; read x"),
        "read x",
    ]);
    window.inspect();
    window.wait("codex waiting", |w| w.texts().contains("1 waiting"));
    window.chord("t");
    window.wait("both need attention", |w| {
        w.texts().contains("1 waiting") && w.texts().contains("1 failed")
    });
    window.chord("t");
    assert_eq!(window.runtime().focused(), Some("terminal-input-2"));

    // ⌘J jumps to the first waiting tab (codex) and then the failed tab (agy).
    window.chord("j");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    assert!(window.texts().lines().any(|line| line == "codex"));

    window.chord("j");
    assert_eq!(window.runtime().focused(), Some("terminal-input-1"));
    assert!(window.texts().lines().any(|line| line == "agy"));
    assert!(window.has("agent-error"));
    assert!(window.has("session-1-failed"));
    assert!(window.texts().lines().any(|line| line == "Failed"));
}

#[test]
fn osc7501_inspector_shows_kind_title_msg_progress_and_subtasks() {
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    let title = b64("Auth migration");
    let msg = b64("Allow running cargo test?");
    let root = report(&format!("state=working:app=agy:title={title}:progress=68"));
    let sub1 = report("id=lint:state=working");
    let sub2 = report(&format!(
        "id=approve:state=blocked:kind=permission:title={title}:msg={msg}:progress=68"
    ));
    let clear = report("state=clear");

    let mut window = Window::sh(&format!(
        "stty -echo; {root}; {sub1}; {sub2}; read a; {clear}; read b"
    ));
    window.inspect();
    window.wait("osc7501 context details", |w| {
        w.has("osc7501-kind") && w.has("osc7501-subtasks")
    });
    assert!(
        !window.has("osc7501-status-strip"),
        "duplicate OSC 7501 status strip should not render"
    );
    let texts = window.texts();
    assert!(
        texts.contains("Waiting for permission"),
        "missing permission state:\n{texts}"
    );
    assert!(texts.contains("Auth migration"), "missing title:\n{texts}");
    assert!(
        texts.contains("Allow running cargo test?"),
        "missing msg:\n{texts}"
    );
    assert!(texts.contains("68%"), "missing progress:\n{texts}");
    assert!(texts.contains("2 sub-tasks"), "missing subtasks:\n{texts}");

    window.enter();
    window.wait("osc7501 details cleared", |w| {
        !w.has("osc7501-kind") && !w.has("osc7501-subtasks")
    });
}

#[test]
fn background_tab_transition_delivers_notification_via_notifier() {
    background_notification(false);
}

#[test]
fn hidden_profile_notification_omits_folder_program_and_question() {
    background_notification(true);
}

fn background_notification(other_profile: bool) {
    use rusterm::notify::{Notification, Notifier};
    use std::sync::{Arc, Mutex};

    struct Spy(Mutex<Vec<Notification>>);
    impl Notifier for Spy {
        fn send(&self, notification: &Notification) {
            self.0.lock().unwrap().push(notification.clone());
        }
    }

    let spy = Arc::new(Spy(Mutex::new(Vec::new())));
    let sink: Arc<dyn Notifier> = Arc::clone(&spy) as Arc<dyn Notifier>;
    let scratch = Scratch::new(if other_profile {
        "profile-notify"
    } else {
        "notify"
    });
    let gate = scratch.0.join("go");
    let blocked = report("state=blocked:app=agy:kind=permission");
    let mut first = sh(&format!(
        "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; {blocked}; read x"
    ));
    first.env.push(("GATE".into(), gate.clone().into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let clipboard = surface_platform::Clipboard::memory();
    let held = clipboard.clone();
    let mut harness = weave_desktop::testing::Harness::open(1000., 600., move |wake| {
        let sink = Arc::clone(&sink);
        rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
        rusterm::live_app_with_notifier(
            move || wake.wake(),
            move || {
                let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(Launch {
                    options: if nth == 1 { &first } else { &second }.clone(),
                    fallback: false,
                })
            },
            held,
            None,
            sink,
        )
    });
    if other_profile {
        for id in [
            "profile-menu-button",
            "profile-add",
            "profile-confirm",
            "profile-close",
        ] {
            if id == "profile-confirm" {
                harness
                    .runtime_mut()
                    .dispatch(surface_app::Event::Text("Work".into()))
                    .unwrap();
                harness.draw();
            }
            harness.runtime_mut().activate(id).unwrap();
            harness.draw();
            harness.draw();
        }
        assert!(harness.runtime().dom().by_id("empty-connect").is_some());
    } else {
        harness.runtime_mut().activate("new-session").unwrap();
    }
    harness.draw();
    harness.draw();
    assert!(spy.0.lock().unwrap().is_empty());

    // Trigger blocked report on hidden tab 0.
    std::fs::write(&gate, "").unwrap();
    let deadline = Instant::now() + PATIENCE;
    while spy.0.lock().unwrap().is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(harness.take_wake(left), "notification never delivered");
    }
    let notes = spy.0.lock().unwrap();
    assert_eq!(notes.len(), 1);
    if other_profile {
        assert_eq!(notes[0].title, "Rusterm · Default");
        assert_eq!(
            notes[0].body,
            format!("Session · {}", rusterm::Status::Waiting.label())
        );
        return;
    }
    assert!(
        notes[0].title.contains("(agy) · Permission"),
        "{:?}",
        notes[0]
    );
}

/// Nothing changes in the tab, so the window has to look again by itself (#414).
#[test]
fn a_sign_in_report_of_agy_notifies_when_it_stays_for_5_seconds() {
    let (mut harness, notes, gate, _scratch) = hidden_tab_of_agy("auth-stays", "read x");
    std::fs::write(&gate, "").unwrap();
    let start = Instant::now();
    while notes.lock().unwrap().is_empty() {
        let left = PATIENCE.saturating_sub(start.elapsed());
        assert!(harness.take_wake(left), "notification never delivered");
    }
    assert!(
        start.elapsed() >= Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    let notes = notes.lock().unwrap();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].title.contains("(agy) · Auth"), "{:?}", notes[0]);
}

#[test]
fn a_sign_in_report_of_agy_that_is_replaced_notifies_nobody() {
    let idle = report("state=idle:app=antigravity");
    let then = format!("sleep 1; {idle}; read x");
    let (mut harness, notes, gate, _scratch) = hidden_tab_of_agy("auth-goes", &then);
    std::fs::write(&gate, "").unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(7) {
        harness.take_wake(Duration::from_millis(100));
    }
    assert!(
        notes.lock().unwrap().is_empty(),
        "{:?}",
        notes.lock().unwrap()
    );
}

type Notes = std::sync::Arc<std::sync::Mutex<Vec<rusterm::notify::Notification>>>;

/// A window with a tab out of view that says it waits to sign in once the file
/// `gate` is there, and then runs `then`.
fn hidden_tab_of_agy(
    name: &str,
    then: &str,
) -> (weave_desktop::testing::Harness, Notes, PathBuf, Scratch) {
    use rusterm::notify::{Notification, Notifier};
    use std::sync::Arc;

    struct Spy(Notes);
    impl Notifier for Spy {
        fn send(&self, notification: &Notification) {
            self.0.lock().unwrap().push(notification.clone());
        }
    }

    let notes = Notes::default();
    let sink: Arc<dyn Notifier> = Arc::new(Spy(Arc::clone(&notes)));
    let scratch = Scratch::new(name);
    let gate = scratch.0.join("go");
    let auth = report("state=blocked:app=antigravity:kind=auth");
    let mut first = sh(&format!(
        "while [ ! -e \"$GATE\" ]; do sleep 0.02; done; {auth}; {then}"
    ));
    first.env.push(("GATE".into(), gate.clone().into()));
    let second = sh("read line");
    let next = AtomicUsize::new(0);
    let clipboard = surface_platform::Clipboard::memory();
    let mut harness = weave_desktop::testing::Harness::open(1000., 600., move |wake| {
        let sink = Arc::clone(&sink);
        rusterm::sign_in_env_of_the_next_window(vec![], Duration::from_secs(1));
        rusterm::live_app_with_notifier(
            move || wake.wake(),
            move || {
                let nth = next.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(Launch {
                    options: if nth == 1 { &first } else { &second }.clone(),
                    fallback: false,
                })
            },
            clipboard,
            None,
            sink,
        )
    });
    harness.runtime_mut().activate("new-session").unwrap();
    harness.draw();
    harness.draw();
    (harness, notes, gate, scratch)
}

#[test]
fn reopen_closed_tab_tier1_revives_live_shell_pid_env_and_scrollback() {
    let mut window = Window::tabs(&[
        "KEEP=alive_123; echo pid:$$; echo SCROLLBACK_MARKER_42; while read cmd; do eval \"$cmd\"; done",
        "echo tab1_ready; exec sleep 100",
    ]);
    window.wait("tab 0 ready", |w| {
        let t = w.grid_of(0).text();
        t.contains("pid:") && t.contains("SCROLLBACK_MARKER_42")
    });
    let original_pid = pid_on(&window.grid_of(0));

    // Open second tab so closing tab 0 leaves tab 1 active.
    window.chord("t");
    window.wait("tab 1 ready", |w| {
        w.grid_of(1).text().contains("tab1_ready")
    });

    // Switch back to tab 0 and soft-close it via Cmd+W.
    window.press("session-0");
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    window.chord("w");
    assert!(!window.has("session-1"), "only one tab left after close");
    assert!(window.has("terminal-grid-1"), "tab 1 is now shown");
    assert!(
        alive(&original_pid),
        "Tier 1 soft-close keeps shell PID {original_pid} alive during grace period"
    );

    // #tab-list popover surfaces #reopen-closed-tab while a closed tab is available.
    window.press("tab-count");
    assert!(window.has("reopen-closed-tab"));
    window
        .runtime_mut()
        .dispatch(surface_app::Event::Cancel)
        .unwrap();
    window.draw();

    // Press Cmd+Shift+T within the grace window: live PTY revives instantaneously!
    window.chord_shift("t");
    assert!(window.has("session-1"), "two tabs again after reopen");
    assert!(
        window.has("terminal-grid-0"),
        "revived original session_id 0 is shown"
    );
    assert_eq!(window.runtime().focused(), Some("terminal-input-0"));
    assert!(
        window.grid_of(0).text().contains("SCROLLBACK_MARKER_42"),
        "original scrollback preserved"
    );

    // Same shell process and shell variable KEEP=alive_123 are still live!
    window.type_text("echo \"revived:$KEEP:$$\"");
    window.enter();
    let expected = format!("revived:alive_123:{original_pid}");
    window.wait("revived shell echo", |w| {
        w.grid_of(0).text().contains(&expected)
    });
}

#[test]
fn reopen_closed_tab_tier1_expiry_reaps_pid_and_tier2_resumes_claude_session() {
    let scratch = Scratch::new("reopen-tier2");
    let claude_dir = scratch.folder("claude-proj");
    let other_dir = scratch.folder("other-proj");
    let file = scratch.0.join("workspaces.json");
    let claude_id = "11111111-2222-3333-4444-555555555555";

    std::fs::write(
        &file,
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "selected": 0,
            "workspaces": [
                {
                    "name": "agents",
                    "folder": claude_dir.to_string_lossy(),
                    "selected": 0,
                    "tabs": [
                        {
                            "folder": claude_dir.to_string_lossy(),
                            "claude_session_id": claude_id,
                            "session_name": "qa:console",
                            "last_status": "waiting"
                        },
                        {
                            "folder": other_dir.to_string_lossy()
                        }
                    ]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let script =
        "echo \"pid:$$ dir:$(basename \"$PWD\")\"; while read line; do echo \"got:$line\"; done";
    let mut window = Window::keeping_with_undo_grace(
        move || {
            Ok(Launch {
                options: sh(script),
                fallback: false,
            })
        },
        file,
        Duration::from_millis(200),
    );

    // Initial Claude tab started and received auto-resume on launch.
    let expected_resume = format!("got:claude --resume {claude_id}");
    window.wait("initial claude tab", |w| {
        // "Starting this tab…" stands there first (#217).
        if !w.has("terminal-grid-0") {
            return false;
        }
        let t = w.grid_of(0).text();
        t.contains("pid:") && t.contains(&expected_resume)
    });
    let old_pid = pid_on(&window.grid_of(0));
    assert_eq!(window.name("session-0"), "qa:console");

    // Soft-close tab 0 via Cmd+W.
    window.chord("w");
    assert!(!window.has("session-1"), "only second tab remains");

    // Wait past the 200ms grace period and let sys_rx background reaper reap old_pid.
    let deadline = Instant::now() + Duration::from_secs(6);
    while alive(&old_pid) && Instant::now() < deadline {
        window.wakes_within(Duration::from_millis(100));
    }
    assert!(
        !alive(&old_pid),
        "expired parked shell PID {old_pid} should be reaped automatically"
    );

    // Press Cmd+Shift+T after expiry: Tier 2 cold reopen spawns a fresh tab in
    // claude_dir, preserves session_name, and sends `claude --resume <id>`.
    window.chord_shift("t");
    assert!(window.has("session-1"), "reopened tab added back");
    assert_eq!(window.name("session-0"), "qa:console");

    // Find the new session ID shown in DOM (it will be 2 since 0 was claude and 1 was lazy tab 1).
    let new_sid = (2u64..10)
        .find(|sid| window.has(&format!("terminal-grid-{sid}")))
        .expect("fresh Tier 2 terminal grid shown");
    let claude_dir_str = claude_dir.to_string_lossy().into_owned();
    window.wait("Tier 2 cold resume", |w| {
        let t = w.grid_of(new_sid).text();
        t.contains(&expected_resume) && t.contains("dir:claude-proj")
    });
    assert!(
        window.texts().contains(&claude_dir_str),
        "info bar should show restored full folder path {claude_dir_str}"
    );
    let new_pid = pid_on(&window.grid_of(new_sid));
    assert_ne!(new_pid, old_pid, "Tier 2 reopen uses a fresh process");
}

#[test]
fn dropping_window_reaps_parked_soft_closed_processes() {
    let mut window = Window::tabs(&["echo pid:$$; exec sleep 100", "echo pid:$$; exec sleep 100"]);
    window.wait("pid 0", |w| w.grid_of(0).text().contains("pid:"));
    let pid0 = pid_on(&window.grid_of(0));

    window.chord("t");
    window.wait("pid 1", |w| w.grid_of(1).text().contains("pid:"));
    let pid1 = pid_on(&window.grid_of(1));

    // Soft-close tab 0 (default 60s grace): PID 0 stays parked and alive.
    window.press("session-0");
    window.chord("w");
    assert!(alive(&pid0), "parked tab 0 is still alive before drop");
    assert!(alive(&pid1), "active tab 1 is still alive before drop");

    // Dropping the window (equivalent to Cmd+Q) must reap BOTH active and parked PIDs.
    drop(window);
    wait_until_gone(&pid0);
    wait_until_gone(&pid1);
}
