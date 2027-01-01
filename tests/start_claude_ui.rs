//! Start Claude and resume a recent session in the window (#75). The shell is
//! a script that acts as rush does at its prompt and logs what it reads. No
//! `claude` is started.

mod support;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rusterm::Launch;
use support::{Routed, Window, PATIENCE};
use surface_app::{EditKey, Event, Key, Modifiers};

const BUTTON: &str = "inspector-start-claude";
const FIELD: &str = "inspector-session-name";
const PREVIEW: &str = "inspector-start-command";

/// One home for all windows of these tests, so that no test reads the real
/// sessions of the user. `/` is the folder of the test shells.
fn home() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!("rusterm-start-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let lines = concat!(
            "{\"type\":\"user\",\"cwd\":\"CWD\"}\n",
            "{\"type\":\"custom-title\",\"customTitle\":\"fix/cart-total\"}\n",
        );
        // One for each test that looks for one: `/` and `/usr` are the folders
        // of their shells.
        for (project, id, cwd) in [("-", "abc-123", "/"), ("-usr", "abc-456", "/usr")] {
            let project = home.join(".claude/projects").join(project);
            std::fs::create_dir_all(&project).unwrap();
            let lines = lines.replace("CWD", cwd);
            std::fs::write(project.join(format!("{id}.jsonl")), lines).unwrap();
        }
        std::env::set_var("HOME", &home);
        // Never the control socket of a running Rusterm.
        std::env::set_var("RUSTERM_SOCKET", home.join("ctl.sock"));
        home
    })
}

fn select_all(window: &mut Window) {
    let edit = Event::Edit {
        key: EditKey::SelectAll,
        extend: false,
        by_word: false,
    };
    window
        .runtime_mut()
        .dispatch(edit)
        .expect("the field takes it");
}

struct Shell {
    window: Window,
    log: PathBuf,
}

/// A window with the Inspector open on a shell at its prompt, or not when
/// `marks` is off.
fn open(test: &str, marks: bool) -> Shell {
    let log = home().join(format!("{test}.log"));
    let mark = if marks { "\\033]133;B\\007" } else { "" };
    let script = format!(
        r#"stty raw -echo
prompt() {{ printf '\r\n$ {mark}\033[?2004h'; }}
prompt
while :; do
    b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
    printf '%s ' "$b" >>'{log}'
    case $b in
        0d) printf '\033[?2004l\033]133;C\007\r\nran'; prompt ;;
    esac
done"#,
        log = log.display()
    );
    let mut window = Window::sh(&script);
    window.see("$");
    window.inspect();
    Shell { window, log }
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x} ")).collect()
}

impl Shell {
    fn read(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn ready(&mut self) {
        self.window
            .wait("an enabled button", |w| w.name(BUTTON) == "Start Claude");
    }

    fn disabled(&mut self, reason: &str) {
        let wanted = format!("Start Claude unavailable: {reason}");
        self.window.wait(&wanted, |w| w.name(BUTTON) == wanted);
    }

    /// Waits until the shell has read `text`, and no more. It reads a byte at a
    /// time, so the window can show a change before the log has all of it.
    #[track_caller]
    fn has_read(&self, text: &str) {
        let wanted = hex(text);
        let deadline = Instant::now() + PATIENCE;
        while self.read().len() < wanted.len() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(self.read(), wanted);
    }

    /// What the shell read, when it has read a whole line.
    fn line(&self) -> String {
        let deadline = Instant::now() + PATIENCE;
        while !self.read().contains("0d ") {
            assert!(Instant::now() < deadline, "no line: {:?}", self.read());
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(300));
        self.read()
    }

    fn command(&self) -> String {
        self.window.name(PREVIEW)
    }
}

#[test]
fn the_shell_content_has_a_name_and_types_it_once() {
    let mut shell = open("start", true);
    shell.ready();
    let command = shell.command();
    assert!(command.starts_with("claude --name='"), "{command}");
    assert!(command.ends_with(":console'"), "{command}");
    // The field does not take focus by itself.
    assert_ne!(shell.window.runtime().focused(), Some(FIELD));
    shell.window.press(BUTTON);
    assert_eq!(shell.line(), hex(&format!("{command}\r")));
    // Focus is in the terminal.
    let focused = shell.window.runtime().focused().map(str::to_owned);
    assert!(
        focused
            .as_deref()
            .is_some_and(|id| id.starts_with("terminal")),
        "{focused:?}"
    );
}

#[test]
fn typed_text_disables_the_button_and_says_why() {
    let mut shell = open("typed", true);
    shell.ready();
    shell.window.type_text("ls");
    shell.disabled("something is typed at the prompt; press Enter or Ctrl+C");
    shell.has_read("ls");
}

#[test]
fn a_shell_without_marks_keeps_the_button_off() {
    let mut shell = open("nomarks", false);
    shell.disabled("this shell does not mark the end of its prompt");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(shell.read(), "");
}

#[test]
fn an_edited_name_is_used_and_control_characters_are_dropped() {
    let mut shell = open("edit", true);
    shell.ready();
    shell.window.press(FIELD);
    select_all(&mut shell.window);
    shell.window.type_text("it's\nmine\u{2028}!");
    shell.window.draw();
    assert_eq!(shell.command(), r"claude --name='it'\''smine!'");
    assert_eq!(shell.window.name(PREVIEW), shell.command());
    // Typing in the field does not reach the shell.
    assert_eq!(shell.read(), "");
    shell.window.press(BUTTON);
    assert_eq!(shell.line(), hex("claude --name='it'\\''smine!'\r"));
}

#[test]
fn an_empty_name_types_plain_claude() {
    let mut shell = open("empty", true);
    shell.ready();
    shell.window.press(FIELD);
    select_all(&mut shell.window);
    let backspace = shell.window.runtime_mut().dispatch(Event::Backspace);
    backspace.expect("the field takes it");
    shell.window.draw();
    assert_eq!(shell.command(), "claude");
    shell.window.press(BUTTON);
    assert_eq!(shell.line(), hex("claude\r"));
}

/// The window of these tests has a font of its own, so the text is measured
/// with that of the app.
#[test]
fn a_long_command_is_cut_inside_the_card_with_an_ellipsis() {
    use surface::TextMeasurer as _;
    let mut fonts = surface_wgpu::TextSystem::default();
    for font in rusterm::fonts() {
        fonts.add_font(font);
    }
    let mut shell = open("long", true);
    shell.ready();
    let long = "customer-checkout-platform-".repeat(3);
    for name in [
        "refactor the billing service tests",
        "iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii",
        &long,
        "長長長長長長長長長長長長長長長長長長長長",
    ] {
        shell.window.press(FIELD);
        select_all(&mut shell.window);
        shell.window.type_text(name);
        shell.window.draw();
        assert!(shell.command().starts_with("claude --name="));
        let dom = shell.window.runtime().dom();
        let preview = dom.by_id(PREVIEW).unwrap();
        let line = dom.children(preview).next().unwrap();
        let line = dom.get(line).unwrap();
        let shown = line.text_value().unwrap();
        let (width, _) = fonts.measure_text(shown, &line.style().text_style(), None);
        assert!(shown.ends_with('…'), "{name}: {shown}");
        // The panel less its padding and that of the card.
        assert!(width <= 260., "{shown}: {width}");
        // A Chinese character takes two columns and is narrower than them.
        let least = if name.is_ascii() { 230. } else { 200. };
        assert!(width >= least, "{shown} is cut too early: {width}");
    }
}

#[test]
fn a_paste_into_the_name_field_does_not_reach_the_shell() {
    let mut shell = open("paste", true);
    shell.ready();
    shell.window.press(FIELD);
    shell.window.clipboard.set_text("x\rrm y\r").unwrap();
    let meta = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    // Not the shortcut of the terminal: the field gets the chord.
    let routed = shell.window.key(Key::Character("v".into()), meta);
    assert_eq!(routed, Routed::Field);
    shell.window.draw();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(shell.read(), "");
}

#[test]
fn a_recent_session_is_listed_and_resumed() {
    let mut shell = open("resume", true);
    shell.ready();
    shell
        .window
        .wait("a recent session", |w| w.has("inspector-resume-0"));
    let texts = shell.window.texts();
    assert!(texts.contains("RECENT SESSION"), "{texts}");
    assert!(texts.contains("fix/cart-total · "), "{texts}");
    assert_eq!(
        shell.window.name("inspector-resume-0"),
        "Resume fix/cart-total"
    );
    shell.window.press("inspector-resume-0");
    // The window looks whether the tab is still open before the line is typed.
    let log = shell.log.clone();
    shell.window.wait("a typed line", |_| {
        std::fs::read_to_string(&log).is_ok_and(|read| read.contains("0d "))
    });
    assert_eq!(shell.line(), hex("claude --resume abc-123\r"));
}

#[test]
fn a_session_of_another_tab_is_listed_only_after_that_tab_lets_it_go() {
    let flag = home().join("held.exit");
    let log = home().join("held.log");
    let layout = home().join("held.json");
    let _ = std::fs::remove_file(&flag);
    let tab = |number: u8, folder: &str, more: &str| {
        format!(
            "{{\"tab_id\":\"00000000-0000-4000-8000-00000000000{number}\",\"folder\":\"{folder}\"{more}}}"
        )
    };
    let saved = format!(
        "{{\"version\":1,\"selected\":0,\"inspector_open\":true,\"workspaces\":[{{\"name\":\"w\",\"folder\":null,\"selected\":0,\"tabs\":[{},{}]}}]}}",
        tab(1, "/usr", ""),
        tab(2, "/tmp", ",\"claude_session_id\":\"abc-456\""),
    );
    std::fs::write(&layout, saved).unwrap();
    // The shell tab is in `/usr`. The other one ends when the flag is there.
    let script = format!(
        r#"if [ "$PWD" != /usr ]; then while [ ! -e '{flag}' ]; do sleep 0.1; done; exit 0; fi
stty raw -echo
printf '\r\n$ \033]133;B\007\033[?2004h'
exec cat >>'{log}'"#,
        flag = flag.display(),
        log = log.display()
    );
    let launch = move || {
        Ok(Launch {
            options: support::sh(&script),
            fallback: false,
        })
    };
    let mut window = Window::keeping(launch, layout);
    window.resize(1280., 800.);
    window.wait("an enabled button", |w| {
        w.has(BUTTON) && w.name(BUTTON) == "Start Claude"
    });
    // The list is read with the first facts.
    thread::sleep(Duration::from_millis(600));
    window.draw();
    assert!(!window.has("inspector-resume-0"), "{}", window.texts());
    // Its shell runs once it was shown (#217).
    window.press("session-1");
    window.wait("its terminal", |w| w.has("terminal-grid-1"));
    window.press("session-0");
    window.draw();
    assert!(!window.has("inspector-resume-0"), "{}", window.texts());
    std::fs::write(&flag, "").unwrap();
    window.wait("the session again", |w| w.has("inspector-resume-0"));
}

#[test]
fn a_shell_tab_has_no_processes_section() {
    let mut shell = open("norow", true);
    shell.ready();
    assert!(shell.window.has("inspector-section-overview"));
    assert!(!shell.window.has("inspector-section-processes"));
}

#[test]
fn an_agent_tab_has_the_processes_section_and_nothing_of_the_shell() {
    let script = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'; sleep 30";
    home();
    let mut window = Window::sh(script);
    window.inspect();
    window.wait("the processes section", |w| {
        w.has("inspector-section-processes")
    });
    assert!(!window.has(BUTTON));
    assert!(!window.has("inspector-resume-0"));
}
