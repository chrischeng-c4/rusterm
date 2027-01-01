//! The Processes page (#64) in the window, with real shells and real child
//! processes. Every secret here is invented.

mod support;

use std::time::{Duration, Instant};

use support::{Scratch, Window, PATIENCE};

/// An invented value, never a real credential.
const SECRET: &str = "Zq7Kx2mV9pLr";

const AGENT: &str = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'";

/// Prints a port, listens on it, and has an invented token in its arguments.
const SERVER: &str = "/usr/bin/python3 -c 'import socket,time; s=socket.socket(); \
    s.bind((\"127.0.0.1\",0)); s.listen(); open(\"PORT\",\"w\").write(str(s.getsockname()[1])); \
    time.sleep(90)'";

/// The names of the rows of the page.
fn rows(window: &Window) -> Vec<(String, String)> {
    let dom = window.runtime().dom();
    let mut found = Vec::new();
    for group in ["inspector-processes-here", "inspector-processes-left"] {
        let Some(top) = dom.by_id(group) else {
            continue;
        };
        let mut left = vec![top];
        while let Some(node) = left.pop() {
            let name = dom.get(node).unwrap().name();
            if !name.is_empty() {
                found.push((group.to_owned(), name.to_owned()));
            }
            left.extend(dom.children(node));
        }
    }
    found
}

fn any(window: &Window, group: &str, part: &str) -> bool {
    rows(window)
        .iter()
        .any(|(g, name)| g.ends_with(group) && name.contains(part))
}

/// Whether a row of `group` is a child whose command is `command` itself, and
/// not the shell that has it in its script.
fn runs(window: &Window, group: &str, command: &str) -> bool {
    rows(window)
        .iter()
        .any(|(g, name)| g.ends_with(group) && name == command)
}

/// Whether a child, not a shell, has `part` in a row of the tab.
fn child(window: &Window, part: &str) -> bool {
    rows(window)
        .iter()
        .any(|(g, name)| g.ends_with("here") && !name.starts_with("sh ") && name.contains(part))
}

fn page(window: &mut Window) {
    window.inspect();
    window.wait("the processes section", |w| {
        w.has("inspector-section-processes")
    });
    if !window.has("inspector-processes") {
        window.press("inspector-section-processes");
    }
}

/// Takes wakes until `done`, which may take some ticks of the sampler.
#[track_caller]
fn until(window: &mut Window, what: &str, done: impl Fn(&Window) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done(window) {
        assert!(Instant::now() < deadline, "no {what}: {:?}", rows(window));
        window.settle(Duration::from_millis(100));
    }
}

fn kill(file: &std::path::Path) {
    for pid in std::fs::read_to_string(file)
        .unwrap_or_default()
        .split_whitespace()
    {
        let _ = std::process::Command::new("/bin/kill").arg(pid).status();
    }
}

struct Pids(std::path::PathBuf);

impl Drop for Pids {
    fn drop(&mut self) {
        kill(&self.0);
    }
}

#[test]
fn a_shell_tab_has_no_processes_or_questions_sections() {
    let mut window = Window::sh("read a");
    window.inspect();
    assert!(window.has("inspector-section-overview"));
    assert!(!window.has("inspector-section-processes"));
    assert!(!window.has("inspector-section-questions"));
}

#[test]
fn a_command_is_listed_in_its_own_tab_with_port_and_hidden_secret() {
    let scratch = Scratch::new("processes-scoped");
    let dir = scratch.0.display().to_string();
    let _pids = Pids(scratch.0.join("pids"));
    let first = format!(
        "cd {dir}; {AGENT}; {server} --token {SECRET} & echo $! >> pids; read a",
        server = SERVER.replace("PORT", "port")
    );
    let second = format!("cd {dir}; {AGENT}; sleep 87 & echo $! >> pids; read a");
    let mut window = Window::tabs(&[&first, &second]);
    page(&mut window);
    let port_file = scratch.0.join("port");
    until(&mut window, "the port file", |_| {
        std::fs::read_to_string(&port_file).is_ok_and(|p| !p.is_empty())
    });
    let port = std::fs::read_to_string(&port_file).unwrap();
    until(&mut window, "the port", |w| {
        any(w, "here", &format!(":{port} listening"))
    });
    assert!(child(&window, "--token ••••••"), "{:?}", rows(&window));
    assert!(!window.texts().contains(SECRET));
    assert!(!runs(&window, "here", "sleep 87"));

    window.chord("t");
    until(&mut window, "the other tab", |w| {
        runs(w, "here", "sleep 87")
    });
    assert!(!window.texts().contains("socket"), "{:?}", rows(&window));
}

#[test]
fn a_detached_process_stays_in_the_other_group_until_it_ends() {
    let scratch = Scratch::new("processes-detached");
    let dir = scratch.0.display().to_string();
    let pids = Pids(scratch.0.join("pids"));
    // The middle shell lives long enough for a tick to see its child.
    let script = format!(
        "cd {dir}; {AGENT}; /bin/sh -c '/bin/sleep 89 & echo $! >> pids; /bin/sleep 6'; read a"
    );
    let mut window = Window::sh(&script);
    page(&mut window);
    until(&mut window, "in the tab", |w| runs(w, "here", "sleep 89"));
    until(&mut window, "left", |w| runs(w, "left", "sleep 89"));
    assert!(!runs(&window, "here", "sleep 89"));
    assert!(window.texts().contains("LEFT THIS TAB (STILL RUNNING)"));
    kill(&pids.0);
    until(&mut window, "ended", |w| !runs(w, "", "sleep 89"));
    assert!(
        !window.texts().contains("LEFT THIS TAB"),
        "no empty heading"
    );
}
